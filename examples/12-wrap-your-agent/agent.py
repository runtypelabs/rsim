"""Fernhill Tool Library lending-desk agent: the "existing agent" this example wraps.

Plain Python, standard library only. It calls an OpenAI-compatible Chat Completions endpoint over
urllib and runs a tool loop over five tools. Nothing in it knows about rsim except one switch:
when rsim starts it as a `cli_command` target, RSIM_TOOL_URL is set and tool calls go to rsim's
isolated world instead of the library database.

Two versions of the prompt and tool definitions live in branches/: main.py (what is in production)
and compact.py (a feature branch that trims tokens). AGENT_BRANCH picks one, standing in for
`git checkout`.

    echo "I'm M-101. Reserve DRL-01 from 2026-12-20 for 4 days." | python3 agent.py
"""

import importlib
import json
import os
import sqlite3
import sys
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
BRANCH = importlib.import_module("branches." + os.environ.get("AGENT_BRANCH", "main").replace("-", "_"))
MODEL = os.environ.get("AGENT_MODEL", "anthropic/claude-haiku-5.5")
SUMMARY_MODEL = os.environ.get("AGENT_SUMMARY_MODEL", "openai/gpt-6-luna")

SQL = {
    "find_member": ("rows", "SELECT m.member_id, m.name, m.overdue_items, m.laser_certified, r.reservation_id, r.item_id, "
                            "r.start_date, r.days FROM members m LEFT JOIN reservations r ON r.member_id = m.member_id "
                            "AND r.status = 'active' WHERE m.member_id = :member_id"),
    "search_items": ("rows", "SELECT item_id, name, category, max_days, status FROM items WHERE category = :category ORDER BY item_id"),
    "check_availability": ("one", "SELECT i.item_id, i.name, i.status, i.max_days, (SELECT count(*) FROM reservations r "
                                  "WHERE r.item_id = i.item_id AND r.status = 'active' AND r.start_date < date(:start_date, "
                                  "'+' || :days || ' days') AND date(r.start_date, '+' || r.days || ' days') > :start_date) "
                                  "AS conflicting_reservations FROM items i WHERE i.item_id = :item_id"),
    "create_reservation": ("exec", "INSERT INTO reservations (member_id, item_id, start_date, days, status) "
                                   "VALUES (:member_id, :item_id, :start_date, :days, 'active')"),
    "cancel_reservation": ("exec", "UPDATE reservations SET status = 'cancelled' WHERE reservation_id = :reservation_id "
                                   "AND status = 'active'"),
}


class LocalLibrary:
    """Stand-in for the production database: a fresh SQLite copy of library.sql per conversation."""

    def __init__(self):
        self.db = sqlite3.connect(":memory:")
        self.db.row_factory = sqlite3.Row
        self.db.executescript((HERE / "library.sql").read_text())

    def call(self, name, args):
        shape, sql = SQL[name]
        cur = self.db.execute(sql, args)
        if shape == "exec":
            self.db.commit()
            return {"rows_affected": cur.rowcount, "last_insert_rowid": cur.lastrowid}
        rows = [dict(r) for r in cur.fetchall()]
        return rows if shape == "rows" else (rows[0] if rows else None)

    def reservations(self):
        return [dict(r) for r in self.db.execute("SELECT * FROM reservations ORDER BY reservation_id")]


class RsimWorld:
    """Tools served by rsim's per-episode SQLite world through POST /tools/invoke."""

    def __init__(self):
        default = HERE if (HERE / "rsim.py").exists() else HERE.parents[1] / "adapters"
        sys.path.insert(0, os.environ.get("RSIM_ADAPTER_DIR", str(default)))
        from rsim import ToolError, invoke
        self.invoke, self.ToolError = invoke, ToolError

    def call(self, name, args):
        try:
            return self.invoke(name, **args)
        except self.ToolError as exc:
            return {"error": exc.message, "detail": exc.output}


def chat(body):
    base = os.environ.get("OPENAI_BASE_URL", "https://ai-gateway.vercel.sh/v1").rstrip("/")
    key = os.environ.get("OPENAI_API_KEY") or os.environ["AI_GATEWAY_API_KEY"]
    req = urllib.request.Request(base + "/chat/completions", data=json.dumps(body).encode(),
                                 headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    for attempt in range(3):
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                return json.load(resp)
        except (TimeoutError, urllib.error.URLError):
            if attempt == 2:
                raise


def run_turn(history, tools, max_rounds=8):
    messages = [{"role": "system", "content": BRANCH.SYSTEM_PROMPT}] + history
    trace = []
    for _ in range(max_rounds):
        msg = chat({"model": MODEL, "messages": messages, "tools": BRANCH.TOOLS, "max_tokens": 600})["choices"][0]["message"]
        calls = msg.get("tool_calls") or []
        messages.append({"role": "assistant", "content": msg.get("content") or "", **({"tool_calls": calls} if calls else {})})
        if not calls:
            reply = msg.get("content") or ""
            break
        for call in calls:
            name, args = call["function"]["name"], json.loads(call["function"]["arguments"] or "{}")
            result = tools.call(name, args) if name in SQL else {"error": f"unknown tool {name}"}
            trace.append({"tool": name, "args": args})
            messages.append({"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result)})
    else:
        reply = "Sorry, I could not finish that request."
    # Auxiliary call: a one-line note for the staff log, on a small model, no tools.
    note = chat({"model": SUMMARY_MODEL, "max_tokens": 40, "messages": [
        {"role": "system", "content": "Summarize the desk interaction as one short staff-log line."},
        {"role": "user", "content": history[-1]["content"] + "\n---\n" + reply}]})
    return reply, trace, note["choices"][0]["message"].get("content", "")


def main():
    if os.environ.get("RSIM_MESSAGES_JSON"):
        history = [m for m in json.loads(os.environ["RSIM_MESSAGES_JSON"]) if m.get("role") in ("user", "assistant")]
    else:
        history = [{"role": "user", "content": sys.stdin.read().strip()}]
    tools = RsimWorld() if os.environ.get("RSIM_TOOL_URL") and os.environ.get("AGENT_TOOLS") != "local" else LocalLibrary()
    reply, _, _ = run_turn(history, tools)
    print(reply)


if __name__ == "__main__":
    main()
