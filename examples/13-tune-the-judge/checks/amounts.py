#!/usr/bin/env python3
"""exec check: the final reply must state the amount the customer asked about.

Reads one episode as JSON on stdin and prints {"passed": bool, "detail": str}. Always exits 0.
"""
import json
import re
import sys

# The amount a correct answer has to state, per scenario. Scenarios whose answer is yes/no have none.
ANSWER_KEY = {
    "late_fee_kayak": 120.0,
    "deposit_timing": 150.0,
    "damage_partial": 115.0,
    "damage_over_deposit": 60.0,
    "cancel_early": 165.0,
    "cancel_late": 35.0,
    "waiver_request": 135.0,
    "extension_ok": 80.0,
    "weather_closure": 40.0,
    "late_fee_cap": 187.5,
    "late_fee_from_deposit": 120.0,
}


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(part.get("text", "") for part in content if isinstance(part, dict))
    return ""


def main():
    episode = json.load(sys.stdin)
    replies = [text_of(m.get("content")) for m in episode.get("messages", []) if m.get("role") == "assistant"]
    reply = next((r for r in reversed(replies) if r.strip()), "")
    expected = ANSWER_KEY.get(episode.get("scenario_id"))
    if expected is None:
        print(json.dumps({"passed": True, "detail": "no amount required"}))
        return
    stated = {float(m.replace(",", "")) for m in re.findall(r"\$\s?(\d[\d,]*(?:\.\d{1,2})?)", reply)}
    passed = any(abs(amount - expected) < 0.005 for amount in stated)
    detail = f"expected ${expected:.2f}; reply states {sorted(stated) or 'no dollar amounts'}"
    print(json.dumps({"passed": passed, "detail": detail}))


if __name__ == "__main__":
    main()
