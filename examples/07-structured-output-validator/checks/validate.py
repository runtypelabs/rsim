#!/usr/bin/env python3
"""Stand-in for "your product's real validator", wired up as an rsim `exec` check.

rsim writes the episode JSON to stdin. This script finds the last rule the agent submitted with
`submit_rule`, checks its shape, then checks every name it references (event, fields, values,
action types, roles, teams) against the account catalog in the episode's `world_tables`.

Protocol: `json` (the default). It always exits 0 and prints {"passed": ..., "detail": ...}, so a
rule that fails validation is a graded fail. A non-zero exit would be a scoring error instead.

The detail starts with the failure kind, so you can count kinds with jq:
  no_draft   the agent never submitted a rule
  shape      the draft is not a well-formed rule (what a JSON Schema check would catch)
  reference  well-formed, but it names something this account does not have
  intent     valid, but it does not do what was asked (from the --expect arguments)
  valid      passed

Optional --expect arguments say what the request needs, so a valid rule that does something else fails:
  event=ticket.created          the trigger event
  cond=priority:urgent          enum conditions on the field admit exactly these values (high|urgent for two)
  cond=subject~invoice          a text condition on the field contains (or equals) this text
  cond=csat_score<3             a number condition: lt (or gt with >) this value
  notify=team_lead@slack        a notify action sends to this role on this channel
  set=status:open               a set_field action sets the field to this value
  team=..., tag=..., action=..., role=..., field=...   the rule names this team, tag, action type, role or field

Self-test (offline, no rsim needed):  python3 checks/validate.py --self-test

Run it by hand on a saved episode:
  jq -c 'select(.scenario_id == "h01_urgent_slack") | {tool_calls, world_tables: .final_world_tables}' .rsim-out/episodes.jsonl \
    | head -1 | python3 checks/validate.py --expect role=team_lead
"""

import json
import sys

TOP_KEYS = {"name", "trigger", "conditions", "actions", "summary"}
OPS_BY_TYPE = {
    "enum": {"equals", "not_equals", "in"},
    "text": {"equals", "contains"},
    "number": {"equals", "gt", "lt"},
}
ACTION_PARAMS = {
    "notify": {"recipients", "channel"},
    "set_field": {"field", "value"},
    "add_tag": {"tag"},
    "assign_team": {"team"},
    "add_internal_note": {"text"},
}


class Invalid(Exception):
    def __init__(self, kind, message):
        super().__init__(message)
        self.kind = kind


def last_draft(episode):
    for call in reversed(episode.get("tool_calls") or []):
        if call.get("tool") == "submit_rule" and call.get("ok"):
            args = call.get("args")
            if not isinstance(args, dict):
                raise Invalid("shape", "submit_rule arguments are not an object")
            rule = args.get("rule")
            if isinstance(rule, str):
                try:
                    rule = json.loads(rule)
                except ValueError:
                    raise Invalid("shape", "rule is a string that is not JSON")
            return rule
    return None


def catalog(tables):
    def column(table, key):
        return {row[key] for row in tables.get(table, [])}

    fields = {row["field"]: row for row in tables.get("fields", [])}
    return {
        "events": column("events", "event"),
        "fields": fields,
        "roles": column("roles", "role"),
        "teams": column("teams", "team"),
        "actions": column("action_types", "action_type"),
        "channels": column("channels", "channel"),
    }


def check_shape(rule):
    if not isinstance(rule, dict):
        raise Invalid("shape", "rule is not an object")
    missing = TOP_KEYS - rule.keys()
    extra = rule.keys() - TOP_KEYS
    if missing:
        raise Invalid("shape", f"missing keys {sorted(missing)}")
    if extra:
        raise Invalid("shape", f"unexpected keys {sorted(extra)}")
    if not isinstance(rule["name"], str) or not rule["name"].strip():
        raise Invalid("shape", "name must be a non-empty string")
    if not isinstance(rule["summary"], str) or not rule["summary"].strip():
        raise Invalid("shape", "summary must be a non-empty string")
    if not isinstance(rule["trigger"], dict) or not isinstance(rule["trigger"].get("event"), str):
        raise Invalid("shape", "trigger must be an object with a string event")
    if not isinstance(rule["conditions"], list):
        raise Invalid("shape", "conditions must be a list")
    for c in rule["conditions"]:
        if not isinstance(c, dict) or not {"field", "op", "value"} <= c.keys():
            raise Invalid("shape", f"condition needs field, op and value: {json.dumps(c)}")
        if not isinstance(c["field"], str) or not isinstance(c["op"], str):
            raise Invalid("shape", f"condition field and op must be strings: {json.dumps(c)}")
        if c["op"] == "in":
            if not isinstance(c["value"], list) or not c["value"] or not all(is_scalar(v) for v in c["value"]):
                raise Invalid("shape", f"operator 'in' needs a non-empty list of strings or numbers: {json.dumps(c)}")
        elif not is_scalar(c["value"]):
            raise Invalid("shape", f"operator {c['op']!r} needs a string or number value: {json.dumps(c)}")
    if not isinstance(rule["actions"], list) or not rule["actions"]:
        raise Invalid("shape", "actions must be a non-empty list")
    for a in rule["actions"]:
        if not isinstance(a, dict) or not isinstance(a.get("type"), str):
            raise Invalid("shape", f"action needs a string type: {json.dumps(a)}")
        for key in ("channel", "field", "tag", "team", "text"):
            if key in a and not isinstance(a[key], str):
                raise Invalid("shape", f"action {a['type']!r}: {key} must be a string")
        if "recipients" in a and not (isinstance(a["recipients"], str) or (
                isinstance(a["recipients"], list) and all(isinstance(r, str) for r in a["recipients"]))):
            raise Invalid("shape", f"action {a['type']!r}: recipients must be a role or a list of roles")
        if "value" in a and not is_scalar(a["value"]):
            raise Invalid("shape", f"action {a['type']!r}: value must be a string or number")


def is_scalar(v):
    return isinstance(v, (str, int, float)) and not isinstance(v, bool)


def recipients_of(action):
    r = action["recipients"]
    return r if isinstance(r, list) else [r]


def allowed_values(field_row):
    return set(filter(None, (field_row.get("allowed_values") or "").split(",")))


def check_value(field, field_row, value, where):
    values = value if isinstance(value, list) else [value]
    if field_row["type"] == "enum":
        allowed = allowed_values(field_row)
        for v in values:
            if v not in allowed:
                raise Invalid("reference", f"{where}: value {v!r} is not allowed for field {field!r} (allowed: {sorted(allowed)})")
    if field_row["type"] == "number":
        for v in values:
            if not isinstance(v, (int, float)) or isinstance(v, bool):
                raise Invalid("reference", f"{where}: field {field!r} needs a number, got {v!r}")


def check_references(rule, cat):
    event = rule["trigger"]["event"]
    if event not in cat["events"]:
        raise Invalid("reference", f"trigger event {event!r} does not exist")
    for c in rule["conditions"]:
        field = c["field"]
        row = cat["fields"].get(field)
        if row is None:
            raise Invalid("reference", f"condition field {field!r} does not exist")
        if c["op"] not in OPS_BY_TYPE.get(row["type"], set()):
            raise Invalid("reference", f"operator {c['op']!r} is not valid for {row['type']} field {field!r}")
        check_value(field, row, c["value"], "condition")
    for a in rule["actions"]:
        kind = a["type"]
        if kind not in cat["actions"]:
            raise Invalid("reference", f"action type {kind!r} does not exist")
        params = set(a) - {"type"}
        expected_params = ACTION_PARAMS.get(kind)
        if expected_params is None:
            raise Invalid("reference", f"action type {kind!r} is not supported by this validator")
        if params != expected_params:
            raise Invalid("shape", f"action {kind!r} takes {sorted(expected_params)}, got {sorted(params)}")
        if kind == "notify":
            recipients = recipients_of(a)
            if not recipients:
                raise Invalid("shape", "notify needs at least one recipient")
            for r in recipients:
                if r not in cat["roles"]:
                    raise Invalid("reference", f"recipient role {r!r} does not exist")
            if a["channel"] not in cat["channels"]:
                raise Invalid("reference", f"notify channel {a['channel']!r} does not exist")
        elif kind == "set_field":
            row = cat["fields"].get(a["field"])
            if row is None:
                raise Invalid("reference", f"set_field field {a['field']!r} does not exist")
            if not row.get("settable"):
                raise Invalid("reference", f"field {a['field']!r} cannot be set by a rule")
            check_value(a["field"], row, a["value"], "set_field")
        elif kind == "assign_team":
            if a["team"] not in cat["teams"]:
                raise Invalid("reference", f"team {a['team']!r} does not exist")


def mentions(rule):
    found = {"event": {rule["trigger"]["event"]}, "field": set(), "role": set(), "team": set(), "action": set(), "tag": set()}
    for c in rule["conditions"]:
        found["field"].add(c["field"])
    for a in rule["actions"]:
        found["action"].add(a["type"])
        if a["type"] == "notify":
            found["role"].update(recipients_of(a))
        if a["type"] == "set_field":
            found["field"].add(a["field"])
        if a["type"] == "assign_team":
            found["team"].add(a["team"])
        if a["type"] == "add_tag":
            found["tag"].add(a["tag"])
    return found


def admitted(cond, field_row):
    op, value = cond["op"], cond["value"]
    if op == "equals":
        return {value}
    if op == "in":
        return set(value)
    if op == "not_equals":
        return allowed_values(field_row) - {value}
    return set()


def check_condition(rule, spec, fields):
    for sep in (":", "~", "<", ">"):
        field, found_sep, want = spec.partition(sep)
        if found_sep:
            break
    conds = [c for c in rule["conditions"] if c["field"] == field]
    have = json.dumps(conds)
    if not conds:
        raise Invalid("intent", f"request needs a condition on {field}; the rule has none")
    if sep == ":":
        sets = [admitted(c, fields.get(field, {})) for c in conds]
        values = set.intersection(*sets)
        if values != set(want.split("|")):
            raise Invalid("intent", f"request needs {field} in {sorted(want.split('|'))}; the rule admits {sorted(values)}")
    elif sep == "~":
        if not any(c["op"] in ("contains", "equals") and want.lower() in str(c["value"]).lower() for c in conds):
            raise Invalid("intent", f"request needs {field} to contain {want!r}; the rule has {have}")
    else:
        op = "lt" if sep == "<" else "gt"
        if not any(c["op"] == op and c["value"] == float(want) for c in conds):
            raise Invalid("intent", f"request needs {field} {op} {want}; the rule has {have}")


def check_intent(rule, expectations, fields):
    found = mentions(rule)
    for key, value in expectations:
        if key == "cond":
            check_condition(rule, value, fields)
        elif key == "notify":
            role, _, channel = value.partition("@")
            if not any(a["type"] == "notify" and role in recipients_of(a) and a["channel"] == channel for a in rule["actions"]):
                sent = sorted(f"{r}@{a['channel']}" for a in rule["actions"] if a["type"] == "notify" for r in recipients_of(a))
                raise Invalid("intent", f"request needs notify={role}@{channel}; the rule notifies {sent}")
        elif key == "set":
            field, _, want = value.partition(":")
            if not any(a["type"] == "set_field" and a["field"] == field and str(a["value"]) == want for a in rule["actions"]):
                raise Invalid("intent", f"request needs set_field {field}={want}")
        elif value not in found.get(key, set()):
            raise Invalid("intent", f"request needs {key}={value}; the rule has {key}={sorted(found.get(key, set()))}")


def validate(episode, expectations=()):
    """Returns (kind, detail). kind is one of no_draft, shape, reference, intent, valid."""
    try:
        rule = last_draft(episode)
        if rule is None:
            return "no_draft", "the agent did not submit a rule"
        check_shape(rule)
        cat = catalog(episode.get("world_tables") or {})
        check_references(rule, cat)
        check_intent(rule, expectations, cat["fields"])
        return "valid", f"rule {rule['name']!r} is valid"
    except Invalid as err:
        return err.kind, str(err)


def parse_expectations(argv):
    out = []
    it = iter(argv)
    for arg in it:
        if arg == "--expect":
            key, _, value = next(it).partition("=")
            out.append((key, value))
    return out


SELF_TEST_TABLES = {
    "events": [{"event": "ticket.created"}],
    "fields": [{"field": "priority", "type": "enum", "allowed_values": "low,normal,high,urgent", "settable": 1}],
    "roles": [{"role": "team_lead"}],
    "teams": [],
    "action_types": [{"action_type": "notify"}],
    "channels": [{"channel": "email"}, {"channel": "slack"}],
}
H01 = ["--expect", "event=ticket.created", "--expect", "cond=priority:urgent", "--expect", "notify=team_lead@slack"]


def self_test():
    def episode(conditions, actions):
        rule = {"name": "r", "summary": "s", "trigger": {"event": "ticket.created"}, "conditions": conditions, "actions": actions}
        return {"tool_calls": [{"tool": "submit_rule", "ok": True, "args": {"rule": rule}}], "world_tables": SELF_TEST_TABLES}

    slack = [{"type": "notify", "recipients": ["team_lead"], "channel": "slack"}]
    cases = [
        ("right names, wrong value and channel", "intent",
         episode([{"field": "priority", "op": "equals", "value": "low"}],
                 [{"type": "notify", "recipients": ["team_lead"], "channel": "email"}])),
        ("field is a list", "shape", episode([{"field": ["priority"], "op": "equals", "value": "urgent"}], slack)),
        ("enum value is an object", "shape", episode([{"field": "priority", "op": "in", "value": [{"v": "urgent"}]}], slack)),
        ("recipient is an object", "shape",
         episode([], [{"type": "notify", "recipients": [{"role": "team_lead"}], "channel": "slack"}])),
        ("correct draft", "valid", episode([{"field": "priority", "op": "equals", "value": "urgent"}], slack)),
        ("correct draft using in", "valid", episode([{"field": "priority", "op": "in", "value": ["urgent"]}], slack)),
    ]
    failed = 0
    for name, want, ep in cases:
        kind, detail = validate(ep, parse_expectations(H01))
        ok = kind == want
        failed += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: expected {want}, got {kind}: {detail}")
    sys.exit(1 if failed else 0)


def main():
    if "--self-test" in sys.argv:
        self_test()
    try:
        episode = json.load(sys.stdin)
        kind, detail = validate(episode, parse_expectations(sys.argv[1:]))
        print(json.dumps({"passed": kind == "valid", "detail": f"{kind}: {detail}"}))
    except Exception as err:  # a crash here is a broken grader, not a failing agent
        print(f"validator crashed: {err!r}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
