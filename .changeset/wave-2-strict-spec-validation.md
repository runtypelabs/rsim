---
rsim: minor
---

Reject unknown fields across `RunSpec` and nested spec tables (`[world]`, `[llm]`, `[target]`, `[[world.tools]]`, `[[variants]]`, `[variants.mutation]`, `[[variants.guards]]`, `[[scenarios]]`, `[[scenarios.assertions]]`, `[[scenarios.faults]]`, and `[decision_llm]`) so typos such as `schema` instead of `schema_sql` fail fast on load instead of being silently ignored.
