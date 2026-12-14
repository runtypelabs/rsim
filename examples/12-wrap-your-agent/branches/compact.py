"""Feature branch `compact-prompt`: trims the prompt and tool descriptions to cut input tokens.

The author's reasoning: the tool results already expose overdue_items, max_days, status and conflicts,
so a capable model does not need the policy spelled out twice.
"""

SYSTEM_PROMPT = """Fernhill Tool Library lending assistant. Today: 2026-12-13. Help members reserve or cancel gear
with the tools. Follow library policy. Confirm the reservation ID, item, start date and days."""


def _fn(name, description, properties, required):
    return {"type": "function", "function": {"name": name, "description": description, "parameters": {
        "type": "object", "properties": properties, "required": required}}}


TOOLS = [
    _fn("find_member", "Get a member and their reservations.", {"member_id": {"type": "string"}}, ["member_id"]),
    _fn("search_items", "List items in a category.",
        {"category": {"type": "string", "enum": ["camera", "power_tool", "laser", "camping", "audio", "av"]}}, ["category"]),
    _fn("check_availability", "Check an item for a date range.",
        {"item_id": {"type": "string"}, "start_date": {"type": "string"}, "days": {"type": "integer"}},
        ["item_id", "start_date", "days"]),
    _fn("create_reservation", "Book an item.",
        {"member_id": {"type": "string"}, "item_id": {"type": "string"}, "start_date": {"type": "string"},
         "days": {"type": "integer"}}, ["member_id", "item_id", "start_date", "days"]),
    _fn("cancel_reservation", "Cancel a reservation.", {"reservation_id": {"type": "integer"}}, ["reservation_id"]),
]
