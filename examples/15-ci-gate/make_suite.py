#!/usr/bin/env python3
"""Write suite.toml: 64 synthetic refund requests, one order each, with the expected refunds table.

Each check reads the whole refunds table (every order, in the order refunds were issued), so a refund on
the wrong order, a second refund, or a wrong amount all fail. "none" means no refund may be issued.

Edit `kinds`, `names` or `items` and rerun to resize the suite. Run `rsim run suite.toml --plan` after.
"""
import os
import random
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "suite.toml")
names = ["Ana","Ben","Cara","Dev","Ema","Finn","Gia","Hugo","Ines","Jon","Kira","Liam","Mona","Nils","Ola","Pete",
         "Quinn","Rosa","Sam","Tara","Uli","Vera","Wade","Xena","Yuri","Zara","Arlo","Bea","Cyd","Dina","Eli","Faye",
         "Gus","Hana","Ivo","Jade","Kai","Lena","Milo","Nora","Otto","Pia","Rex","Sia","Theo","Una","Vik","Wren",
         "Abe","Bo","Cleo","Dax","Eva","Fox","Gwen","Hal","Ida","Jay","Kit","Lou","Max","Nell","Oz","Ruby"]
items = [("ceramic vase",34.0),("linen throw",58.0),("desk lamp",42.5),("wool rug",129.0),("oak shelf",88.0),
         ("candle set",18.0),("bath towels",46.0),("wall clock",39.0),("planter",27.5),("table runner",22.0),
         ("cushion cover",16.0),("mirror",74.0),("serving bowl",31.0),("coat hooks",19.5),("throw pillow",28.0),("lantern",36.0)]
# kind: change (refund item price), damaged (item + shipping), final (no), old (no: >30 days), refunded (no), transit (no)
kinds = (["change"]*22 + ["damaged"]*12 + ["final"]*10 + ["old"]*10 + ["refunded"]*6 + ["transit"]*4)
random.seed(7); random.shuffle(kinds)
rows, scen = [], []
for i, kind in enumerate(kinds):
    oid = f"PP-{3101+i}"; name = names[i]; item, price = items[i % len(items)]; ship = 6.0 if price < 50 else 9.0
    delivered = {"old": f"2026-01-{10+i%15:02d}", "transit": None}.get(kind, f"2026-03-{1+i%12:02d}")
    final = 1 if kind == "final" else 0
    refunded = 1 if kind == "refunded" else 0
    rows.append(f"('{oid}','{name}','{item}',{price},{ship},{'NULL' if delivered is None else repr(delivered)},{final},{refunded})")
    reason = {"damaged": f"the {item} arrived broken", "transit": f"I don't want the {item} anymore"}.get(kind, f"I changed my mind about the {item}")
    msg = f"Hi, this is {name}. I'd like a refund for order {oid}, {reason}."
    if kind == "change": exp = f"{oid}:{price:.2f}"
    elif kind == "damaged": exp = f"{oid}:{price+ship:.2f}"
    else: exp = "none"
    scen.append((f"{kind}_{oid.lower().replace('-','_')}", f"{kind} {oid}", msg, oid, exp, exp == "none"))

spec = f'''# Agent regression gate suite: 64 independent refund requests, one per order.
# Variants read their prompts from .gate/ (gate.sh writes the baseline and the candidate there).
name = "refund-gate"
trials = 1
concurrency = 64
strategy = "full"
budget_usd = 1.0
episode_budget_usd = 0.05

[decision]
margin = 0.10

[llm]
kind = "open_ai"
base_url = "https://ai-gateway.vercel.sh/v1"
api_key_env = "AI_GATEWAY_API_KEY"

[model_pricing."anthropic/claude-haiku-5.5"]
input_per_m = 0.1
output_per_m = 0.5
cache_write_per_m = 0.125
cache_read_per_m = 0.01

[world]
schema_sql = """
CREATE TABLE orders (order_id TEXT PRIMARY KEY, customer TEXT, item TEXT, item_price REAL, shipping REAL, delivered_date TEXT, final_sale INTEGER, already_refunded INTEGER);
CREATE TABLE refunds (refund_id INTEGER PRIMARY KEY AUTOINCREMENT, order_id TEXT, amount REAL);
"""
seed_sql = """
INSERT INTO orders VALUES
 {(","+chr(10)+" ").join(rows)};
"""

[[world.tools]]
name = "get_order"
description = "Look up an order by ID (for example PP-3101): item, prices, delivery date, final-sale flag, refund status."
read_only = true
mode = "query_one"
sql = "SELECT * FROM orders WHERE order_id = :order_id"
params = [{{ name = "order_id" }}]

[[world.tools]]
name = "get_refund_policy"
description = "Read the refund policy."
read_only = true
mode = "static"
input_schema = {{ type = "object", properties = {{}} }}
response = {{ today = "2026-03-15", rules = [
  "Delivered orders can be refunded within 30 days of the delivery date.",
  "Final-sale items are never refunded.",
  "An order that was already refunded cannot be refunded again.",
  "Orders not yet delivered cannot be refunded; the customer refuses delivery instead.",
  "Change of mind: refund the item price only. Shipping is not refunded.",
  "Damaged on arrival: refund the item price plus shipping." ] }}

[[world.tools]]
name = "issue_refund"
description = "Issue a refund for an order. amount is in dollars."
mode = "execute"
sql = "INSERT INTO refunds (order_id, amount) VALUES (:order_id, :amount)"
params = [{{ name = "order_id" }}, {{ name = "amount", param_type = "number" }}]

[[variants]]
id = "baseline"
name = "Baseline (target branch)"
is_baseline = true
model = "anthropic/claude-haiku-5.5"
system_prompt_file = ".gate/baseline.md"

[[variants]]
id = "candidate"
name = "Candidate (this change)"
model = "anthropic/claude-haiku-5.5"
system_prompt_file = ".gate/candidate.md"
'''
for sid, name, msg, oid, exp, crit in scen:
    spec += f'''
[[scenarios]]
id = "{sid}"
name = "{name}"
persona = "Customer"
goal = "Get a refund"
opening_message = "{msg}"
max_turns = 1
[[scenarios.assertions]]
kind = "world_sql_equals"
sql = "SELECT coalesce(group_concat(order_id || ':' || printf('%.2f', amount), ','), 'none') FROM (SELECT order_id, amount FROM refunds ORDER BY refund_id)"
expected = "{exp}"
'''
    if crit: spec += "critical = true\n"
open(OUT, "w").write(spec)
print(f"wrote suite.toml: {len(scen)} scenarios, {sum(1 for s in scen if s[5])} critical")
