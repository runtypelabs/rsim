# Live shipment lookup

## Sub-features

Discover local catalogs, smoke-test real tool use, or compare repeated trials
across function callbacks, a POSIX command shim and MCP. Only the inference
is live. The order and fresh random tracking code are synthetic. The first
prompt contains the order ID, not the answer.

## How to get to it (user POV)

Build and run doctor as in [the skill](../../SKILL.md). Run
`scripts/control_rsim.py discover --json`. Discovery only reads local
configuration and GETs /v1/models on IPv4 loopback: oMLX (configured
port or 8000), Ollama (11434), LM Studio (1234) and llama.cpp (8080).
A settings_error means to check oMLX configuration and the requested key. Empty results mean no supported catalog responded. A listed model may not
support tools. Confirm the server and model are trusted and local; even
a loopback server could forward requests. No key is sent by default.
For authorized oMLX only, add `--provider omlx --use-omlx-key` to use its
configured key from ~/.omlx/settings.json. No other authenticated local
engines are supported.

## Driving it with control_rsim.py

Replace MODEL_ID with a listed chat model. The following are **separate**
permissions. Never expand one approved smoke test into a benchmark.

```sh
scripts/control_rsim.py live --provider omlx --use-omlx-key --model MODEL_ID --confirm-live --json
scripts/control_rsim.py benchmark --provider omlx --use-omlx-key --model MODEL_ID --trials 3 --confirm-live --json
```

Live runs one function episode. Benchmark runs 1–10 trials (default 3) per
interface and model. Repeat --model for up to three local models. Each episode
allows two chat rounds, up to 512 generated tokens each, 90 seconds per
upstream request and 210 seconds per turn. Rate-limit retries can add HTTP
attempts. For CLI the model chooses an orders command. The target accepts
only the mapped lookup and never invokes a shell. Function and MCP use the
same model-facing schema with different execution paths.

Inspect the new evidence folder: live.json, requests/*.jsonl (bodies,
tool decisions and usage without headers), episodes.jsonl, report.json and
manifest.json. Require ok=true and a fresh, graded live episode per trial,
two requests, positive prompt and completion counts on each response, one executed track_order for ORD-731,
and a final answer containing the returned tracking code matching the sole
SQLite row. CLI also records one wire-observed run_command; do not count it as
another execution. Compare per-variant trials, passes, mean latency, tokens
and estimated cost. A failed episode fails the verification.

## Gotchas

- Local cost is reported as zero provider fees, not a measure of energy use.
  A few repeats on one order are not a statistical model ranking.
- Real OpenAI is a separate paid action. Obtain explicit approval for the
  model, rates, trial count and spend limit. Set OPENAI_API_KEY outside the
  command. Use --provider open_ai with one --model, --confirm-live,
  --budget-usd (up to 10), --input-per-m and --output-per-m in USD per
  million tokens. No discovery or automatic fallback. The preflight estimates
  two requests of 8192 input and 512 output tokens per episode at the supplied
  rates. rsim also meters against that budget. This is not a provider billing
  guarantee; use an account spending limit. Use a Chat Completions model
  supporting tools and max_tokens.
- Missing usage, rejected tools and timeouts are not passes. Retain the failed
  manifest. Do not retry, switch engines or increase the budget without permission.
