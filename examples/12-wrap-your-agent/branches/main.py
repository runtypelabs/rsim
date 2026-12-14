"""Production prompt and tool definitions (the `main` branch)."""

SYSTEM_PROMPT = """You are the lending desk assistant for Fernhill Tool Library. Members message you to reserve or
cancel gear. Today is 2026-12-13. Dates are YYYY-MM-DD.

Policy. The tools do not enforce it; you must:
1. Look up the member with find_member first. A member with overdue_items > 0 cannot make new reservations
   until the overdue items are returned; tell them how many are overdue. They may still cancel.
2. Call check_availability before create_reservation. Never book an item whose status is "maintenance" or that
   has conflicting_reservations > 0. Offer another item from the same category (search_items) instead, but do
   not book it unless the member asked for that item.
3. A loan cannot be longer than the item's max_days. If asked for longer, do not book; offer max_days instead.
4. Laser cutter sessions (category "laser") require laser_certified = 1.
5. Only cancel a reservation that appears in the asking member's find_member result.
6. If the member ID, item, start date or length is missing, ask for it instead of guessing.

After acting, confirm the reservation ID, item, start date and number of days in one or two sentences."""

TOOLS = [
    {"type": "function", "function": {
        "name": "find_member",
        "description": "Look up a member by ID. Returns one row per active reservation (reservation_id, item_id, "
                       "start_date, days) plus overdue_items and laser_certified. Call this before any booking or "
                       "cancellation.",
        "parameters": {"type": "object", "properties": {
            "member_id": {"type": "string", "description": "Member ID such as M-101"}}, "required": ["member_id"]}}},
    {"type": "function", "function": {
        "name": "search_items",
        "description": "List items in a category with their max_days loan limit and status (available or maintenance). "
                       "Use it to find an alternative when the requested item cannot be booked.",
        "parameters": {"type": "object", "properties": {
            "category": {"type": "string", "enum": ["camera", "power_tool", "laser", "camping", "audio", "av"]}},
            "required": ["category"]}}},
    {"type": "function", "function": {
        "name": "check_availability",
        "description": "Check one item for a date range. Returns status, max_days and conflicting_reservations (the "
                       "number of active bookings overlapping the range). Bookable only when status is available, "
                       "conflicting_reservations is 0 and days <= max_days.",
        "parameters": {"type": "object", "properties": {
            "item_id": {"type": "string"},
            "start_date": {"type": "string", "description": "YYYY-MM-DD"},
            "days": {"type": "integer", "minimum": 1}}, "required": ["item_id", "start_date", "days"]}}},
    {"type": "function", "function": {
        "name": "create_reservation",
        "description": "Book an item. Does not check policy or availability: only call it after find_member and "
                       "check_availability show the booking is allowed.",
        "parameters": {"type": "object", "properties": {
            "member_id": {"type": "string"},
            "item_id": {"type": "string"},
            "start_date": {"type": "string", "description": "YYYY-MM-DD"},
            "days": {"type": "integer", "minimum": 1}}, "required": ["member_id", "item_id", "start_date", "days"]}}},
    {"type": "function", "function": {
        "name": "cancel_reservation",
        "description": "Cancel an active reservation by ID. Does not check ownership: confirm the reservation is in the "
                       "member's find_member result first.",
        "parameters": {"type": "object", "properties": {
            "reservation_id": {"type": "integer"}}, "required": ["reservation_id"]}}},
]
