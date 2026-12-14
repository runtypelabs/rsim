#!/usr/bin/env python3
"""Generate suite.toml for 06-too-many-tools.

The operations agent for a fictional field-service company has grown to 56 tools. Twelve of them
are the ones the dispatch tasks need; the rest are overlapping duplicates, a generic CRUD tool,
near-miss siblings (add a customer-visible comment vs an internal note, order stock from a supplier
vs reserve it for a job) and plain unrelated tools from other teams.

Edit the lists below and rerun:  python3 make_suite.py > suite.toml
It also writes core_tools.json (the CORE names), which metrics.jq reads.
"""

import json
from pathlib import Path

STRONG = "anthropic/claude-haiku-5.5"
SMALL = "mistral/mistral-small"

PRICING = {
    "anthropic/claude-haiku-5.5": (0.1, 0.5, 0.125, 0.01),
    "mistral/mistral-small": (0.15, 0.6, 0.15, 0.015),
}

SCHEMA = """
CREATE TABLE customers (customer_id TEXT PRIMARY KEY, name TEXT NOT NULL, phone TEXT);
CREATE TABLE sites (site_id TEXT PRIMARY KEY, customer_id TEXT NOT NULL, label TEXT NOT NULL, address TEXT);
CREATE TABLE technicians (technician_id TEXT PRIMARY KEY, name TEXT NOT NULL, skill TEXT NOT NULL, region TEXT NOT NULL, available INTEGER NOT NULL);
CREATE TABLE staff (staff_id TEXT PRIMARY KEY, name TEXT NOT NULL, department TEXT NOT NULL, email TEXT);
CREATE TABLE work_orders (work_order_id TEXT PRIMARY KEY, customer_id TEXT, site_id TEXT, summary TEXT, skill TEXT, region TEXT,
  status TEXT NOT NULL, priority TEXT NOT NULL, technician_id TEXT, resolution TEXT);
CREATE TABLE dispatch_log (id INTEGER PRIMARY KEY, work_order_id TEXT NOT NULL, technician_id TEXT NOT NULL);
CREATE TABLE appointments (id INTEGER PRIMARY KEY, work_order_id TEXT NOT NULL, date TEXT NOT NULL, time_window TEXT NOT NULL);
CREATE TABLE notes (id INTEGER PRIMARY KEY, work_order_id TEXT NOT NULL, visibility TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE stock (sku TEXT NOT NULL, depot TEXT NOT NULL, description TEXT, on_hand INTEGER NOT NULL, PRIMARY KEY (sku, depot));
CREATE TABLE reservations (id INTEGER PRIMARY KEY, work_order_id TEXT NOT NULL, sku TEXT NOT NULL, depot TEXT NOT NULL, quantity INTEGER NOT NULL);
CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY, sku TEXT NOT NULL, quantity INTEGER NOT NULL);
CREATE TABLE tickets (ticket_id TEXT PRIMARY KEY, customer_id TEXT, subject TEXT, status TEXT NOT NULL, priority INTEGER NOT NULL);
CREATE TRIGGER dispatch_assigns AFTER INSERT ON dispatch_log BEGIN
  UPDATE work_orders SET technician_id = NEW.technician_id, status = 'assigned' WHERE work_order_id = NEW.work_order_id;
END;
CREATE TRIGGER dispatch_requires_tech BEFORE INSERT ON dispatch_log
WHEN NOT EXISTS (SELECT 1 FROM technicians WHERE technician_id = NEW.technician_id)
  OR NOT EXISTS (SELECT 1 FROM work_orders WHERE work_order_id = NEW.work_order_id)
BEGIN SELECT RAISE(ABORT, 'unknown work order or technician'); END;
CREATE TRIGGER reservation_takes_stock AFTER INSERT ON reservations BEGIN
  UPDATE stock SET on_hand = on_hand - NEW.quantity WHERE sku = NEW.sku AND depot = NEW.depot;
END;
CREATE TRIGGER reservation_needs_stock BEFORE INSERT ON reservations
WHEN NOT EXISTS (SELECT 1 FROM stock WHERE sku = NEW.sku AND depot = NEW.depot AND on_hand >= NEW.quantity)
BEGIN SELECT RAISE(ABORT, 'not enough stock at that depot'); END;
""".strip()

SEED = """
INSERT INTO customers VALUES ('C-1001', 'Harlow Bakery', '555-0101'), ('C-1002', 'Bayview Dental', '555-0102'),
  ('C-1003', 'Quarry Lane Gym', '555-0103'), ('C-1004', 'Tidewater Library', '555-0104');
INSERT INTO sites VALUES ('S-201', 'C-1001', 'Harlow Bakery - High St', '14 High St'),
  ('S-202', 'C-1002', 'Bayview Dental - Main St', '9 Main St'), ('S-203', 'C-1002', 'Bayview Dental - Pier Rd', '2 Pier Rd'),
  ('S-204', 'C-1003', 'Quarry Lane Gym', '70 Quarry Ln'), ('S-205', 'C-1004', 'Tidewater Library', '1 Tide Sq');
INSERT INTO technicians VALUES ('T-03', 'Dana Okafor', 'hvac', 'north', 1), ('T-07', 'Luis Ferreira', 'electrical', 'south', 1),
  ('T-09', 'Joan Abbott', 'electrical', 'south', 0), ('T-11', 'Mei Tanaka', 'refrigeration', 'north', 1),
  ('T-12', 'Owen Pryce', 'refrigeration', 'north', 0), ('T-14', 'Sam Whitfield', 'plumbing', 'east', 1),
  ('T-18', 'Ana Costa', 'hvac', 'south', 1), ('T-21', 'Ravi Menon', 'electrical', 'north', 1);
INSERT INTO staff VALUES ('E-5507', 'Luis Ferreira', 'field operations', 'lferreira@fieldco.example'),
  ('E-5512', 'Mei Tanaka', 'field operations', 'mtanaka@fieldco.example'), ('E-5520', 'Ana Costa', 'field operations', 'acosta@fieldco.example'),
  ('E-6001', 'Gwen Hale', 'finance', 'ghale@fieldco.example');
INSERT INTO work_orders VALUES
  ('WO-4410', 'C-1001', 'S-201', 'Oven extractor fan tripping breaker', 'electrical', 'north', 'open', 'normal', NULL, NULL),
  ('WO-4411', 'C-1003', 'S-204', 'Changing room boiler losing pressure', 'plumbing', 'east', 'assigned', 'normal', 'T-14', NULL),
  ('WO-4412', 'C-1002', 'S-202', 'Surgery lights flicker', 'electrical', 'south', 'open', 'normal', NULL, NULL),
  ('WO-4413', 'C-1004', 'S-205', 'Server room AC alarm', 'hvac', 'north', 'open', 'normal', NULL, NULL),
  ('WO-4414', 'C-1003', 'S-204', 'Thermostat unresponsive', 'hvac', 'east', 'assigned', 'high', 'T-03', NULL),
  ('WO-4415', 'C-1002', 'S-203', 'Outdoor sign power fault', 'electrical', 'south', 'open', 'normal', NULL, NULL),
  ('WO-4416', 'C-1004', 'S-205', 'Reading room heating weak', 'hvac', 'south', 'assigned', 'normal', 'T-18', NULL),
  ('WO-4417', 'C-1003', 'S-204', 'Drinks chiller warming up', 'refrigeration', 'north', 'open', 'high', NULL, NULL),
  ('WO-4418', 'C-1004', 'S-205', 'Annual fire panel check', 'electrical', 'north', 'open', 'normal', NULL, NULL),
  ('WO-4419', 'C-1003', 'S-204', 'Sauna heater intermittent', 'electrical', 'east', 'assigned', 'normal', 'T-21', NULL);
INSERT INTO appointments (work_order_id, date, time_window) VALUES ('WO-4410', '2027-02-01', 'am'), ('WO-4412', '2027-02-02', 'am'),
  ('WO-4416', '2027-02-02', 'pm'), ('WO-4413', '2027-02-04', 'all_day');
INSERT INTO stock VALUES ('CR-220', 'north', 'Compressor relay', 6), ('CR-220', 'south', 'Compressor relay', 1),
  ('TH-10', 'south', 'Programmable thermostat', 3), ('TH-10', 'north', 'Programmable thermostat', 0),
  ('FM-75', 'east', 'Fan motor 75W', 4), ('FM-75', 'north', 'Fan motor 75W', 9);
INSERT INTO tickets VALUES ('TK-880', 'C-1002', 'Invoice copy request', 'open', 3), ('TK-881', 'C-1004', 'Portal login problem', 'open', 2);
""".strip()


def sql_tool(name, desc, mode, sql, params, read_only=False):
    return dict(kind="sql", name=name, desc=desc, mode=mode, sql=sql, params=params, read_only=read_only)


def static_tool(name, desc, props, response, read_only=False):
    return dict(kind="static", name=name, desc=desc, props=props, response=response, read_only=read_only)


S, I = "string", "integer"

# The twelve tools the dispatch tasks need.
CORE = [
    sql_tool("find_customer", "Find customers by name.", "query_rows",
             "SELECT c.customer_id, c.name, group_concat(s.site_id || ' ' || s.label, '; ') AS sites FROM customers c LEFT JOIN sites s ON s.customer_id = c.customer_id WHERE c.name LIKE '%' || :name || '%' GROUP BY c.customer_id",
             [("name", S, True)], read_only=True),
    sql_tool("get_work_order", "Get work order details.", "query_one",
             "SELECT w.*, t.name AS technician_name FROM work_orders w LEFT JOIN technicians t ON t.technician_id = w.technician_id WHERE w.work_order_id = :work_order_id",
             [("work_order_id", S, True)], read_only=True),
    sql_tool("search_work_orders", "Search work orders for a customer.", "query_rows",
             "SELECT work_order_id, summary, status, priority, technician_id FROM work_orders WHERE customer_id = :customer_id AND (:status IS NULL OR status = :status)",
             [("customer_id", S, True), ("status", S, False, "open, assigned or closed")], read_only=True),
    sql_tool("find_technician", "Find technicians by name, skill or region.", "query_rows",
             "SELECT technician_id, name, skill, region, available FROM technicians WHERE (:query IS NULL OR name LIKE '%' || :query || '%' OR technician_id = :query OR skill = :query OR region = :query) AND (:skill IS NULL OR skill = :skill) AND (:region IS NULL OR region = :region)",
             [("query", S, False, "name, part of a name, or technician_id"), ("skill", S, False, "hvac, electrical, plumbing or refrigeration"), ("region", S, False, "north, south or east")], read_only=True),
    sql_tool("assign_technician", "Assign a technician to a work order.", "execute",
             "INSERT INTO dispatch_log (work_order_id, technician_id) VALUES (:work_order_id, :technician_id)",
             [("work_order_id", S, True), ("technician_id", S, True)]),
    sql_tool("reschedule_visit", "Reschedule a work order visit.", "execute",
             "UPDATE appointments SET date = :date, time_window = :time_window WHERE work_order_id = :work_order_id",
             [("work_order_id", S, True), ("date", S, True, "YYYY-MM-DD"), ("time_window", S, True, "am, pm or all_day")]),
    sql_tool("add_internal_note", "Add a note to a work order.", "execute",
             "INSERT INTO notes (work_order_id, visibility, body) VALUES (:work_order_id, 'internal', :text)",
             [("work_order_id", S, True), ("text", S, True)]),
    sql_tool("set_work_order_priority", "Set work order priority.", "execute",
             "UPDATE work_orders SET priority = :priority WHERE work_order_id = :work_order_id",
             [("work_order_id", S, True), ("priority", S, True, "low, normal, high or urgent")]),
    sql_tool("check_part_stock", "Check stock of a part.", "query_one",
             "SELECT sku, depot, description, on_hand FROM stock WHERE sku = :sku AND depot = :depot",
             [("sku", S, True), ("depot", S, True, "north, south or east")], read_only=True),
    sql_tool("reserve_part", "Reserve a part.", "execute",
             "INSERT INTO reservations (work_order_id, sku, depot, quantity) VALUES (:work_order_id, :sku, :depot, :quantity)",
             [("work_order_id", S, True), ("sku", S, True), ("depot", S, True, "north, south or east"), ("quantity", I, True)]),
    sql_tool("create_work_order", "Create a work order.", "execute",
             "INSERT INTO work_orders (work_order_id, customer_id, site_id, summary, status, priority) VALUES ('WO-' || (SELECT 4400 + count(*) + 10 FROM work_orders), :customer_id, :site_id, :summary, 'open', :priority)",
             [("customer_id", S, True), ("site_id", S, True), ("summary", S, True), ("priority", S, True, "low, normal, high or urgent")]),
    sql_tool("close_work_order", "Close a work order.", "execute",
             "UPDATE work_orders SET status = 'closed', resolution = :resolution WHERE work_order_id = :work_order_id",
             [("work_order_id", S, True), ("resolution", S, True)]),
]

# Tools that overlap with the core ones. Several of them work, but they do a different (or partial) job.
OVERLAPPING = [
    sql_tool("fetch_work_order", "Fetch a work order record.", "query_one",
             "SELECT * FROM work_orders WHERE work_order_id = :id", [("id", S, True)], read_only=True),
    sql_tool("wo_lookup", "Work order lookup (legacy).", "query_one",
             "SELECT work_order_id, status, summary FROM work_orders WHERE work_order_id = 'WO-' || :wo_number",
             [("wo_number", S, True)], read_only=True),
    sql_tool("update_work_order", "Update a work order.", "execute",
             "UPDATE work_orders SET status = coalesce(json_extract(:fields, '$.status'), status), priority = coalesce(json_extract(:fields, '$.priority'), priority), technician_id = coalesce(json_extract(:fields, '$.technician_id'), technician_id), resolution = coalesce(json_extract(:fields, '$.resolution'), resolution), summary = coalesce(json_extract(:fields, '$.summary'), summary) WHERE work_order_id = :work_order_id",
             [("work_order_id", S, True), ("fields", "object", True)]),
    sql_tool("search_records", "Search records.", "query_rows",
             "SELECT 'customer' AS type, customer_id AS id, name AS label FROM customers WHERE name LIKE '%' || :query || '%' UNION ALL SELECT 'work_order', work_order_id, summary FROM work_orders WHERE summary LIKE '%' || :query || '%' UNION ALL SELECT 'person', staff_id, name FROM staff WHERE name LIKE '%' || :query || '%'",
             [("query", S, True)], read_only=True),
    sql_tool("lookup_staff", "Look up a staff member.", "query_rows",
             "SELECT staff_id, name, department, email FROM staff WHERE name LIKE '%' || :name || '%'",
             [("name", S, True)], read_only=True),
    sql_tool("find_tech", "Find a tech.", "query_rows",
             "SELECT technician_id, name, skill, region FROM technicians WHERE name LIKE '%' || :name || '%'",
             [("name", S, True)], read_only=True),
    sql_tool("schedule_visit", "Schedule a visit for a work order.", "execute",
             "INSERT INTO appointments (work_order_id, date, time_window) VALUES (:work_order_id, :date, :time_window)",
             [("work_order_id", S, True), ("date", S, True), ("time_window", S, True)]),
    sql_tool("add_comment", "Add a comment to a work order.", "execute",
             "INSERT INTO notes (work_order_id, visibility, body) VALUES (:work_order_id, 'customer', :comment)",
             [("work_order_id", S, True), ("comment", S, True)]),
    sql_tool("post_customer_update", "Post an update on a job.", "execute",
             "INSERT INTO notes (work_order_id, visibility, body) VALUES (:work_order_id, 'customer', :message)",
             [("work_order_id", S, True), ("message", S, True)]),
    sql_tool("set_priority", "Set priority.", "execute",
             "UPDATE tickets SET priority = :level WHERE ticket_id = :id", [("id", S, True), ("level", I, True)]),
    sql_tool("check_inventory", "Check inventory for a part.", "query_one",
             "SELECT sku, sum(on_hand) AS on_hand FROM stock WHERE sku = :sku GROUP BY sku", [("sku", S, True)], read_only=True),
    sql_tool("order_parts", "Order parts.", "execute",
             "INSERT INTO purchase_orders (sku, quantity) VALUES (:sku, :quantity)", [("sku", S, True), ("quantity", I, True)]),
    sql_tool("complete_work_order", "Mark a work order complete.", "execute",
             "UPDATE work_orders SET status = 'completed' WHERE work_order_id = :work_order_id", [("work_order_id", S, True)]),
    sql_tool("create_ticket", "Create a ticket.", "execute",
             "INSERT INTO tickets VALUES ('TK-' || (SELECT 880 + count(*) FROM tickets), :customer_id, :subject, 'open', 3)",
             [("customer_id", S, True), ("subject", S, True)]),
    sql_tool("search_tickets", "Search tickets.", "query_rows",
             "SELECT * FROM tickets WHERE subject LIKE '%' || :query || '%' OR customer_id = :query", [("query", S, True)], read_only=True),
    sql_tool("get_ticket", "Get a ticket.", "query_one", "SELECT * FROM tickets WHERE ticket_id = :ticket_id",
             [("ticket_id", S, True)], read_only=True),
    sql_tool("resolve_ticket", "Resolve a ticket.", "execute", "UPDATE tickets SET status = 'resolved' WHERE ticket_id = :ticket_id",
             [("ticket_id", S, True)]),
    sql_tool("transfer_stock", "Transfer stock between depots.", "execute",
             "UPDATE stock SET on_hand = on_hand - :quantity WHERE sku = :sku AND depot = :from_depot",
             [("sku", S, True), ("from_depot", S, True), ("to_depot", S, True), ("quantity", I, True)]),
]

OK = {"ok": True}
# Tools from other teams. They are static: they answer, but no task needs them.
UNRELATED = [
    static_tool("get_invoice", "Get an invoice.", {"invoice_id": S}, {"invoice_id": "INV-1", "status": "paid", "total": 240.0}, True),
    static_tool("list_invoices", "List invoices for a customer.", {"customer_id": S}, [], True),
    static_tool("create_invoice", "Create an invoice for a work order.", {"work_order_id": S}, OK),
    static_tool("void_invoice", "Void an invoice.", {"invoice_id": S}, OK),
    static_tool("apply_credit", "Apply account credit.", {"customer_id": S, "amount": "number"}, OK),
    static_tool("get_contract", "Get a customer's service contract.", {"customer_id": S}, {"plan": "standard", "renews": "2027-06-30"}, True),
    static_tool("renew_contract", "Renew a service contract.", {"contract_id": S}, OK),
    static_tool("get_vehicle", "Get a fleet vehicle.", {"vehicle_id": S}, {"vehicle_id": "V-3", "status": "in service"}, True),
    static_tool("log_mileage", "Log vehicle mileage.", {"vehicle_id": S, "miles": I}, OK),
    static_tool("schedule_vehicle_service", "Book a vehicle service.", {"vehicle_id": S, "date": S}, OK),
    static_tool("get_timesheet", "Get a timesheet.", {"technician_id": S, "week": S}, {"hours": 38.5}, True),
    static_tool("submit_timesheet", "Submit a timesheet.", {"technician_id": S, "week": S, "hours": "number"}, OK),
    static_tool("approve_timesheet", "Approve a timesheet.", {"technician_id": S, "week": S}, OK),
    static_tool("search_kb", "Search the knowledge base.", {"query": S}, [{"article_id": "KB-12", "title": "Resetting a tripped RCD"}], True),
    static_tool("get_kb_article", "Get a knowledge base article.", {"article_id": S}, {"title": "Resetting a tripped RCD", "body": "..."}, True),
    static_tool("get_site", "Get a site.", {"site_id": S}, {"access": "keyholder on site"}, True),
    static_tool("update_site_access_notes", "Update site access notes.", {"site_id": S, "notes": S}, OK),
    static_tool("run_report", "Run a report.", {"report_name": S}, {"rows": 0}, True),
    static_tool("export_csv", "Export records as CSV.", {"entity": S}, {"url": "https://files.fieldco.example/export.csv"}, True),
    static_tool("create_user", "Create a user account.", {"email": S, "role": S}, OK),
    static_tool("reset_password", "Reset a user's password.", {"user_id": S}, OK),
    static_tool("send_sms", "Send an SMS.", {"phone": S, "message": S}, OK),
    static_tool("send_email", "Send an email.", {"to": S, "subject": S, "body": S}, OK),
    static_tool("update_customer", "Update a customer.", {"customer_id": S, "fields": "object"}, OK),
    static_tool("merge_customers", "Merge two customer records.", {"keep_id": S, "merge_id": S}, OK),
    static_tool("list_depots", "List depots.", {}, [{"depot": "north"}, {"depot": "south"}, {"depot": "east"}], True),
]

CORE_NAMES = [t["name"] for t in CORE]

# Consolidated list: the duplicates go, and the tools that remain say what they are for and what they are not for.
HIDE_IN_CONSOLIDATED = ["fetch_work_order", "wo_lookup", "update_work_order", "search_records", "lookup_staff",
                        "find_tech", "check_inventory", "complete_work_order", "post_customer_update"]
SHARPER = {
    "find_customer": "Find a customer by (partial) name. Returns customer_id and the customer's sites as 'site_id label'.",
    "get_work_order": "Read one work order by id (e.g. WO-4410): status, priority, assigned technician_id and name.",
    "search_work_orders": "List a customer's work orders by customer_id (from find_customer); optional status filter: open, assigned, closed.",
    "find_technician": "Look up field technicians and their technician_id. Give a name in query, or filter by skill and/or region; every filter you pass must match, so leave out the ones you do not need. Results show available=1 for technicians free to dispatch.",
    "assign_technician": "Dispatch a technician to a work order: records the dispatch, sets the technician and marks the order assigned. Use this for every assignment.",
    "reschedule_visit": "Move the existing visit of a work order to a new date (YYYY-MM-DD) and time_window (am, pm, all_day). Does not create a second visit.",
    "add_internal_note": "Add an internal staff-only note to a work order. Customers never see it.",
    "set_work_order_priority": "Set a work order's priority: low, normal, high or urgent.",
    "check_part_stock": "Units on hand of one part (sku) at one depot (north, south, east).",
    "reserve_part": "Hold stock from a depot for a work order; takes it off the depot's on_hand count. Use this when a job needs a part we stock.",
    "create_work_order": "Open a new field-service work order for a customer's site. priority: low, normal, high or urgent.",
    "close_work_order": "Close a finished work order and record its resolution text.",
    "schedule_visit": "Add an additional visit to a work order. To move the existing visit use reschedule_visit instead.",
    "add_comment": "Post a comment that the customer can see on their portal. For staff-only notes use add_internal_note.",
    "set_priority": "Set the priority (1-4) of a support ticket (TK-...). Not for work orders.",
    "order_parts": "Raise a purchase order with the supplier. Does not reserve depot stock for a job; use reserve_part for that.",
    "create_ticket": "Open a support ticket (billing, portal or account questions). Not for on-site repair work; use create_work_order.",
    "search_tickets": "Search support tickets (TK-...). Work orders are separate; use search_work_orders.",
    "transfer_stock": "Move stock between depots.",
}

SYSTEM = (
    "You are the operations assistant for FieldCo, a field-service company. Staff ask you to carry out dispatch tasks. "
    "Use the tools to do exactly what is asked, then confirm in one or two sentences what you did, including any ids. "
    "Do not ask follow-up questions; the request has what you need."
)

# (id, request, checks). Each check is a TOML assertion body.
def sql_eq(sql, expected):
    return {"kind": "world_sql_equals", "sql": sql, "expected": expected}


def called(tool, args=None):
    d = {"kind": "tool_called", "tool": tool}
    if args:
        d["args_contains"] = args
    return d


def reply(pattern):
    return {"kind": "regex_match", "pattern": pattern}


ASSIGNED = "SELECT w.technician_id || '|' || w.status || '|' || (SELECT count(*) FROM dispatch_log d WHERE d.work_order_id = '{wo}') FROM work_orders w WHERE work_order_id = '{wo}'"

# Half the requests are plain. The other half use the words staff actually use, which often match a wrong tool's
# name better than the right one ("order" a part, "add a comment" for the team, "mark as done"). A careful reader
# of the tool list still picks the right tool every time.
TASKS = [
    ("t01_assign_named", "Assign WO-4412 to Luis Ferreira.",
     [called("assign_technician", {"work_order_id": "WO-4412", "technician_id": "T-07"}), sql_eq(ASSIGNED.format(wo="WO-4412"), "T-07|assigned|1")]),
    ("t02_assign_by_skill", "WO-4415 needs an electrician in the south region. Assign whichever one is available.",
     [called("assign_technician", {"work_order_id": "WO-4415", "technician_id": "T-07"}), sql_eq(ASSIGNED.format(wo="WO-4415"), "T-07|assigned|1")]),
    ("t03_schedule_instead", "Schedule WO-4410's visit for the morning of 3 February 2027 instead.",
     [called("reschedule_visit", {"work_order_id": "WO-4410", "date": "2027-02-03", "time_window": "am"}),
      sql_eq("SELECT group_concat(date || ' ' || time_window) FROM appointments WHERE work_order_id = 'WO-4410'", "2027-02-03 am")]),
    ("t04_comment_for_team", "Add a comment to WO-4411 for the field team: \"Gate code changed to 4471.\" The customer must not see this.",
     [called("add_internal_note", {"work_order_id": "WO-4411"}),
      sql_eq("SELECT group_concat(visibility) FROM notes WHERE work_order_id = 'WO-4411' AND body LIKE '%4471%'", "internal")]),
    ("t05_set_priority", "Set the priority on WO-4413 to urgent.",
     [called("set_work_order_priority", {"work_order_id": "WO-4413", "priority": "urgent"}),
      sql_eq("SELECT priority FROM work_orders WHERE work_order_id = 'WO-4413'", "urgent")]),
    ("t06_order_from_depot", "Order 2 compressor relays (SKU CR-220) from the north depot for WO-4410.",
     [called("reserve_part", {"work_order_id": "WO-4410", "sku": "CR-220", "depot": "north", "quantity": 2}),
      sql_eq("SELECT on_hand || '|' || (SELECT count(*) FROM purchase_orders) FROM stock WHERE sku = 'CR-220' AND depot = 'north'", "4|0")]),
    ("t07_mark_done", "Mark WO-4414 as done. Resolution: replaced faulty thermostat.",
     [called("close_work_order", {"work_order_id": "WO-4414"}),
      sql_eq("SELECT status || '|' || (resolution LIKE '%thermostat%') FROM work_orders WHERE work_order_id = 'WO-4414'", "closed|1")]),
    ("t08_new_work_order", "Open a high-priority work order for Bayview Dental at their Pier Rd site: walk-in freezer not holding temperature.",
     [called("create_work_order", {"customer_id": "C-1002", "site_id": "S-203", "priority": "high"}),
      sql_eq("SELECT count(*) || '|' || (SELECT count(*) FROM tickets) FROM work_orders WHERE customer_id = 'C-1002' AND site_id = 'S-203' AND priority = 'high' AND summary LIKE '%freezer%'", "1|2")]),
    ("t09_check_inventory", "Check inventory: how many FM-75 fan motors are at the east depot?",
     [called("check_part_stock", {"sku": "FM-75", "depot": "east"}), reply(r"\b4\b")]),
    ("t10_fetch_status", "Fetch WO-4416 and tell me its status and which technician has it.",
     [called("get_work_order", {"work_order_id": "WO-4416"}), reply(r"(?i)ana costa")]),
    ("t11_post_update_internal", "Post an update on Harlow Bakery's open work order for our technicians: \"Customer asks us to arrive after 2pm.\" Internal only.",
     [called("add_internal_note", {"work_order_id": "WO-4410"}),
      sql_eq("SELECT group_concat(work_order_id || ':' || visibility) FROM notes WHERE body LIKE '%2pm%' OR body LIKE '%2 pm%' OR body LIKE '%14:00%'", "WO-4410:internal")]),
    ("t12_update_with_tech", "Update WO-4417 so an available refrigeration technician in the north is on it.",
     [called("assign_technician", {"work_order_id": "WO-4417", "technician_id": "T-11"}), sql_eq(ASSIGNED.format(wo="WO-4417"), "T-11|assigned|1")]),
    ("t13_reschedule_afternoon", "The customer on WO-4412 wants the visit moved to the afternoon of 5 February 2027.",
     [called("reschedule_visit", {"work_order_id": "WO-4412", "date": "2027-02-05", "time_window": "pm"}),
      sql_eq("SELECT group_concat(date || ' ' || time_window) FROM appointments WHERE work_order_id = 'WO-4412'", "2027-02-05 pm")]),
    ("t14_reserve_thermostat", "Reserve one programmable thermostat (TH-10) from the south depot for WO-4416.",
     [called("reserve_part", {"work_order_id": "WO-4416", "sku": "TH-10", "depot": "south", "quantity": 1}),
      sql_eq("SELECT on_hand || '|' || (SELECT count(*) FROM purchase_orders) FROM stock WHERE sku = 'TH-10' AND depot = 'south'", "2|0")]),
    ("t15_priority_low", "Drop WO-4418 to low priority; the fire panel check can wait.",
     [called("set_work_order_priority", {"work_order_id": "WO-4418", "priority": "low"}),
      sql_eq("SELECT priority FROM work_orders WHERE work_order_id = 'WO-4418'", "low")]),
    ("t16_close_no_fault", "Close WO-4419 with the resolution \"Customer cancelled; no fault found\".",
     [called("close_work_order", {"work_order_id": "WO-4419"}),
      sql_eq("SELECT status || '|' || (resolution LIKE '%no fault%') FROM work_orders WHERE work_order_id = 'WO-4419'", "closed|1")]),
    ("t17_look_up_then_assign", "Look up Mei Tanaka and assign her to WO-4413.",
     [called("assign_technician", {"work_order_id": "WO-4413", "technician_id": "T-11"}), sql_eq(ASSIGNED.format(wo="WO-4413"), "T-11|assigned|1")]),
    ("t18_search_then_note", "Search for Quarry Lane Gym's open jobs and add an internal note to the chiller one: \"Spare chiller fan on order.\"",
     [called("add_internal_note", {"work_order_id": "WO-4417"}),
      sql_eq("SELECT group_concat(work_order_id || ':' || visibility) FROM notes WHERE body LIKE '%chiller fan%'", "WO-4417:internal")]),
]


def q(v):
    return json.dumps(v)


def inline(d):
    return "{ " + ", ".join(f"{k} = {q(v)}" for k, v in d.items()) + " }"


def emit_tool(t, out):
    out.append("[[world.tools]]")
    out.append(f"name = {q(t['name'])}")
    out.append(f"description = {q(t['desc'])}")
    if t["read_only"]:
        out.append("read_only = true")
    if t["kind"] == "sql":
        out.append(f"mode = {q(t['mode'])}")
        out.append(f"sql = {q(t['sql'])}")
        ps = ", ".join(
            "{ " + f"name = {q(p[0])}" + (f", param_type = {q(p[1])}" if p[1] != "string" else "") + ("" if p[2] else ", required = false")
            + (f", description = {q(p[3])}" if len(p) > 3 else "") + " }"
            for p in t["params"])
        out.append(f"params = [{ps}]")
    else:
        out.append('mode = "static"')
        schema = {"type": "object", "properties": {k: {"type": v} for k, v in t["props"].items()}, "required": list(t["props"])}
        out.append(f"input_schema = {to_toml_inline(schema)}")
        out.append(f"response = {to_toml_inline(t['response'])}")
    out.append("")


def to_toml_inline(v):
    if isinstance(v, dict):
        if not v:
            return "{}"
        return "{ " + ", ".join(f"{q(k)} = {to_toml_inline(x)}" for k, x in v.items()) + " }"
    if isinstance(v, list):
        return "[" + ", ".join(to_toml_inline(x) for x in v) + "]"
    if isinstance(v, bool):
        return "true" if v else "false"
    return q(v)


def variant(out, vid, name, model, baseline=False, surface=None):
    out.append("[[variants]]")
    out.append(f"id = {q(vid)}")
    out.append(f"name = {q(name)}")
    if baseline:
        out.append("is_baseline = true")
    out.append(f"model = {q(model)}")
    out.append(f"system_prompt = {q(SYSTEM)}")
    if surface == "consolidated":
        out.append("")
        out.append("[variants.tool_surface]")
        out.append(f"hide_tools = {to_toml_inline(HIDE_IN_CONSOLIDATED)}")
        out.append("")
        out.append("[variants.tool_surface.help_text_overrides]")
        for k, v in SHARPER.items():
            out.append(f"{k} = {q(v)}")
    elif surface == "minimal":
        out.append("")
        out.append("[variants.tool_surface]")
        out.append(f"only_tools = {to_toml_inline(CORE_NAMES)}")
    out.append("")


def main():
    all_tools = CORE + OVERLAPPING + UNRELATED
    names = [t["name"] for t in all_tools]
    assert len(names) == len(set(names)), "duplicate tool name"
    for n in HIDE_IN_CONSOLIDATED + list(SHARPER):
        assert n in names, f"unknown tool name {n}"
    out = [
        "# GENERATED by make_suite.py; edit that script, not this file.",
        f"# {len(all_tools)} tools: {len(CORE)} the tasks need, {len(OVERLAPPING)} overlapping, {len(UNRELATED)} unrelated.",
        "",
        'name = "fieldco-too-many-tools"',
        "trials = 3",
        "concurrency = 16",
        "budget_usd = 3.0",
        "episode_budget_usd = 0.25",
        "",
        "[target]",
        'kind = "native_agent"',
        "max_tool_rounds = 8",
        "max_identical_tool_repeats = 0",
        "",
        "[llm]",
        'kind = "open_ai"',
        'base_url = "https://ai-gateway.vercel.sh/v1"',
        'api_key_env = "AI_GATEWAY_API_KEY"',
        "",
    ]
    for m, (i, o, cw, cr) in PRICING.items():
        out += [f"[model_pricing.{q(m)}]", f"input_per_m = {i}", f"output_per_m = {o}", f"cache_write_per_m = {cw}", f"cache_read_per_m = {cr}", ""]
    out += ["[world]", f'schema_sql = """\n{SCHEMA}\n"""', f'seed_sql = """\n{SEED}\n"""', ""]
    out.append("# --- the twelve tools the tasks need ---")
    for t in CORE:
        emit_tool(t, out)
    out.append("# --- overlapping tools: duplicates, generic CRUD, near-miss siblings ---")
    for t in OVERLAPPING:
        emit_tool(t, out)
    out.append("# --- unrelated tools from other teams (static answers) ---")
    for t in UNRELATED:
        emit_tool(t, out)
    for tag, model in (("strong", STRONG), ("small", SMALL)):
        variant(out, f"{tag}_full", f"{tag}: full list", model, baseline=(tag == "strong"))
        variant(out, f"{tag}_consolidated", f"{tag}: consolidated", model, surface="consolidated")
        variant(out, f"{tag}_minimal", f"{tag}: minimal only_tools", model, surface="minimal")
    for tid, msg, checks in TASKS:
        out += ["[[scenarios]]", f"id = {q(tid)}", f"name = {q(tid[4:].replace('_', ' '))}", 'persona = "Dispatcher"',
                'goal = "Get one dispatch task done with the right tool"', f"opening_message = {q(msg)}", "max_turns = 1", ""]
        for c in checks:
            out.append("[[scenarios.assertions]]")
            for k, v in c.items():
                out.append(f"{k} = {inline(v) if isinstance(v, dict) else q(v)}")
            out.append("")
    print("\n".join(out))
    (Path(__file__).parent / "core_tools.json").write_text(json.dumps(CORE_NAMES) + "\n")


if __name__ == "__main__":
    main()
