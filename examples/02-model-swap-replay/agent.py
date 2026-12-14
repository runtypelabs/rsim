"""Quillstack billing assistant: a small synthetic support agent used to produce a recorded corpus.

It speaks the OpenAI Chat Completions API over urllib, runs a tool loop against in-process
fake billing data, and after each conversation makes one auxiliary call (a ticket title on a
small model) the way many production agents do. Point OPENAI_BASE_URL at `rsim proxy` to record.

    python3 agent.py --model anthropic/claude-sonnet-5.5 --conversations conversations.json
"""

import argparse
import concurrent.futures
import json
import os
import sys
import urllib.request

SYSTEM_PROMPT = """You are the billing assistant for Quillstack, a team workspace product.
Answer workspace admins' questions about plans, seats, invoices and add-ons.
- Look up the workspace before answering anything about it. Quote prices and dates only from tool results.
- When the admin needs a capability, recommend the cheapest option that fully meets the stated need,
  comparing an add-on on the current plan with an upgrade when both exist. Show the monthly cost of each.
- Use quote_change for any seat or plan change so the proration is exact. You cannot make changes yourself;
  tell the admin which button to press (Settings > Billing) when they want to proceed.
- Be brief: at most five sentences or a short list."""

TOOLS = [
    {"type": "function", "function": {
        "name": "get_workspace",
        "description": "Plan, seats, billing cycle, renewal date, region and active add-ons for a workspace.",
        "parameters": {"type": "object", "properties": {
            "workspace_id": {"type": "string", "description": "Like WS-1042"}}, "required": ["workspace_id"]}}},
    {"type": "function", "function": {
        "name": "get_plan",
        "description": "Per-seat price, seat cap and features of a plan (basic, pro or enterprise), with the add-ons it allows.",
        "parameters": {"type": "object", "properties": {
            "plan": {"type": "string", "enum": ["basic", "pro", "enterprise"]}}, "required": ["plan"]}}},
    {"type": "function", "function": {
        "name": "list_invoices",
        "description": "The last invoices of a workspace with line items.",
        "parameters": {"type": "object", "properties": {
            "workspace_id": {"type": "string"}}, "required": ["workspace_id"]}}},
    {"type": "function", "function": {
        "name": "quote_change",
        "description": "Exact quote for changing a workspace's plan and/or seat count: prorated charge today, new monthly total, "
                       "and whether the change is allowed now.",
        "parameters": {"type": "object", "properties": {
            "workspace_id": {"type": "string"},
            "plan": {"type": "string", "enum": ["basic", "pro", "enterprise"]},
            "seats": {"type": "integer", "minimum": 1}}, "required": ["workspace_id", "plan", "seats"]}}},
]

PLANS = {
    "basic": {"price_per_seat": 8, "seat_cap": 25, "storage_gb": 50, "sso": False,
              "audit_log_retention_days": 30, "api_requests_per_min": 100, "support": "email, 2 business days",
              "addons": {"audit_retention_1y": 40, "extra_storage_100gb": 20, "priority_support": 60}},
    "pro": {"price_per_seat": 15, "seat_cap": 200, "storage_gb": 1000, "sso": "SAML",
            "audit_log_retention_days": 365, "api_requests_per_min": 1000, "support": "chat, 4 hours",
            "addons": {"extra_storage_100gb": 20, "eu_data_residency": 150}},
    "enterprise": {"price_per_seat": 24, "seat_cap": None, "storage_gb": 5000, "sso": "SAML + SCIM",
                   "audit_log_retention_days": 2555, "api_requests_per_min": 5000, "support": "named manager, 1 hour",
                   "eu_data_residency": "included", "addons": {"extra_storage_100gb": 15}},
}

WORKSPACES = {
    "WS-1042": {"plan": "basic", "seats": 6, "cycle": "monthly", "renews": "2027-01-04", "region": "us", "addons": []},
    "WS-1180": {"plan": "basic", "seats": 22, "cycle": "monthly", "renews": "2027-01-11", "region": "us", "addons": ["extra_storage_100gb"]},
    "WS-1377": {"plan": "basic", "seats": 12, "cycle": "annual", "renews": "2027-06-30", "region": "eu", "addons": []},
    "WS-2210": {"plan": "pro", "seats": 34, "cycle": "monthly", "renews": "2026-12-28", "region": "us", "addons": []},
    "WS-2391": {"plan": "pro", "seats": 9, "cycle": "annual", "renews": "2027-03-15", "region": "eu", "addons": []},
    "WS-2604": {"plan": "pro", "seats": 140, "cycle": "annual", "renews": "2027-09-01", "region": "us", "addons": ["extra_storage_100gb"]},
    "WS-3307": {"plan": "pro", "seats": 40, "cycle": "annual", "renews": "2027-02-20", "region": "us", "addons": []},
    "WS-3415": {"plan": "pro", "seats": 18, "cycle": "monthly", "renews": "2027-01-02", "region": "eu", "addons": ["eu_data_residency"]},
    "WS-4020": {"plan": "enterprise", "seats": 310, "cycle": "annual", "renews": "2027-04-01", "region": "eu", "addons": []},
    "WS-4188": {"plan": "basic", "seats": 25, "cycle": "monthly", "renews": "2027-01-09", "region": "us", "addons": ["priority_support"]},
    "WS-5102": {"plan": "basic", "seats": 3, "cycle": "monthly", "renews": "2026-12-19", "region": "us", "addons": ["audit_retention_1y"]},
    "WS-5560": {"plan": "pro", "seats": 75, "cycle": "monthly", "renews": "2027-01-05", "region": "us", "addons": []},
}

INVOICES = {
    "WS-1042": [{"id": "INV-7101", "date": "2026-12-04", "total": 48, "lines": [["6 basic seats", 48]]},
                {"id": "INV-6890", "date": "2026-11-04", "total": 40, "lines": [["5 basic seats", 40]]}],
    "WS-1180": [{"id": "INV-7140", "date": "2026-12-11", "total": 228, "lines": [["22 basic seats", 176], ["extra_storage_100gb", 20],
                                                                                 ["proration: 4 seats added 2026-11-27", 32]]},
                {"id": "INV-6921", "date": "2026-11-11", "total": 164, "lines": [["18 basic seats", 144], ["extra_storage_100gb", 20]]}],
    "WS-2210": [{"id": "INV-7055", "date": "2026-11-28", "total": 510, "lines": [["34 pro seats", 510]]},
                {"id": "INV-6800", "date": "2026-10-28", "total": 510, "lines": [["34 pro seats", 510]]}],
    "WS-3415": [{"id": "INV-7092", "date": "2026-12-02", "total": 420, "lines": [["18 pro seats", 270], ["eu_data_residency", 150]]},
                {"id": "INV-6850", "date": "2026-11-02", "total": 270, "lines": [["18 pro seats", 270]]}],
    "WS-4188": [{"id": "INV-7120", "date": "2026-12-09", "total": 260, "lines": [["25 basic seats", 200], ["priority_support", 60]]},
                {"id": "INV-6905", "date": "2026-11-09", "total": 260, "lines": [["25 basic seats", 200], ["priority_support", 60]]}],
    "WS-5102": [{"id": "INV-7010", "date": "2026-11-19", "total": 64, "lines": [["3 basic seats", 24], ["audit_retention_1y", 40]]}],
    "WS-5560": [{"id": "INV-7130", "date": "2026-12-05", "total": 1275, "lines": [["75 pro seats", 1125], ["failed payment retry fee", 150]]},
                {"id": "INV-6880", "date": "2026-11-05", "total": 1125, "lines": [["75 pro seats", 1125]]}],
}

TODAY = "2026-12-13"


def days_left(renews):
    y, m, d = (int(x) for x in renews.split("-"))
    ty, tm, td = (int(x) for x in TODAY.split("-"))
    return max(0, (y - ty) * 365 + (m - tm) * 30 + (d - td))


def quote_change(workspace_id, plan, seats):
    ws = WORKSPACES.get(workspace_id)
    if ws is None:
        return {"error": f"unknown workspace {workspace_id}"}
    target = PLANS[plan]
    if target["seat_cap"] is not None and seats > target["seat_cap"]:
        return {"allowed": False, "reason": f"{plan} allows at most {target['seat_cap']} seats"}
    current_monthly = PLANS[ws["plan"]]["price_per_seat"] * ws["seats"]
    new_monthly = target["price_per_seat"] * seats
    downgrade = new_monthly < current_monthly
    if downgrade and ws["cycle"] == "annual":
        return {"allowed": False, "reason": "annual plans can only reduce plan or seats at renewal",
                "earliest_effective": ws["renews"], "new_monthly_total": new_monthly}
    cycle_days = 365 if ws["cycle"] == "annual" else 30
    remaining = min(days_left(ws["renews"]), cycle_days)
    months = 12 if ws["cycle"] == "annual" else 1
    prorated = round((new_monthly - current_monthly) * months * remaining / cycle_days, 2)
    return {"allowed": True, "effective": TODAY if not downgrade else ws["renews"],
            "prorated_charge_today": max(prorated, 0) if not downgrade else 0,
            "current_monthly_total": current_monthly, "new_monthly_total": new_monthly,
            "note": "add-ons are billed separately and are unchanged"}


def run_tool(name, args):
    try:
        if name == "get_workspace":
            ws = WORKSPACES.get(args.get("workspace_id", ""))
            return {"error": "workspace not found"} if ws is None else {"workspace_id": args["workspace_id"], **ws}
        if name == "get_plan":
            plan = PLANS.get(args.get("plan", ""))
            return {"error": "unknown plan"} if plan is None else {"plan": args["plan"], **plan}
        if name == "list_invoices":
            return {"invoices": INVOICES.get(args.get("workspace_id", ""), [])}
        if name == "quote_change":
            return quote_change(args["workspace_id"], args["plan"], int(args["seats"]))
    except (KeyError, ValueError, TypeError) as exc:
        return {"error": f"bad arguments: {exc}"}
    return {"error": f"unknown tool {name}"}


def chat(body):
    base = os.environ.get("OPENAI_BASE_URL", "https://ai-gateway.vercel.sh/v1").rstrip("/")
    key = os.environ.get("OPENAI_API_KEY") or os.environ["AI_GATEWAY_API_KEY"]
    req = urllib.request.Request(base + "/chat/completions", data=json.dumps(body).encode(),
                                 headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=120) as resp:
        return json.load(resp)


def converse(model, title_model, message, max_rounds=6):
    messages = [{"role": "system", "content": SYSTEM_PROMPT}, {"role": "user", "content": message}]
    tools_used = []
    reply = ""
    for _ in range(max_rounds):
        out = chat({"model": model, "messages": messages, "tools": TOOLS, "max_tokens": 700})
        msg = out["choices"][0]["message"]
        calls = msg.get("tool_calls") or []
        messages.append({"role": "assistant", "content": msg.get("content") or "", **({"tool_calls": calls} if calls else {})})
        if not calls:
            reply = msg.get("content") or ""
            break
        for call in calls:
            args = json.loads(call["function"]["arguments"] or "{}")
            tools_used.append(call["function"]["name"])
            result = run_tool(call["function"]["name"], args)
            messages.append({"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result)})
    # Auxiliary call: a ticket title for the CRM. No tools, different system prompt, small model.
    title = chat({"model": title_model, "max_tokens": 30, "messages": [
        {"role": "system", "content": "Write a ticket title of at most eight words. Reply with the title only."},
        {"role": "user", "content": message}]})["choices"][0]["message"].get("content", "")
    return {"reply": reply, "tools": tools_used, "title": title.strip()}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", default="anthropic/claude-sonnet-5.5")
    ap.add_argument("--title-model", default="anthropic/claude-haiku-5.5")
    ap.add_argument("--conversations", default="conversations.json")
    ap.add_argument("--only", help="run one conversation id")
    ap.add_argument("--workers", type=int, default=6)
    args = ap.parse_args()
    convos = json.load(open(args.conversations))
    if args.only:
        convos = [c for c in convos if c["id"] == args.only]

    def one(c):
        try:
            return c["id"], converse(args.model, args.title_model, c["message"])
        except Exception as exc:  # keep the batch going; report at the end
            return c["id"], {"error": str(exc)}

    failed = 0
    with concurrent.futures.ThreadPoolExecutor(args.workers) as pool:
        for cid, result in pool.map(one, convos):
            failed += "error" in result
            print(json.dumps({"id": cid, **result}), flush=True)
    print(f"{len(convos) - failed}/{len(convos)} conversations completed", file=sys.stderr)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
