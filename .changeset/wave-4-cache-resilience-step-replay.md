---
rsim: minor
---

Scope cache keys to per-variant/scenario/judge model pricing and behavioral variant fields (so adding unrelated `[model_pricing]` entries or promoting a candidate to baseline reuses cached episodes), add bounded retries on transient upstream LLM timeouts/connection errors across OpenAI Chat, OpenAI Responses, and Anthropic Messages (skipped when hosted settlement requires strict single-attempt accounting), write partial `step-replay` reports on upstream errors and align truncated-reply exit codes with summary output, and clarify the `--plan` `spend unknown` message.
