---
rsim: minor
---

`report.json` now says which versions its result is true of. New optional fields: `engine_version` (the rsim version), `created_at` (RFC 3339 UTC) and `stamp`, which holds full SHA-256 digests of each arm's prompt and tool definitions, the checks and the scenarios, with the requested model, the model names the provider returned, and the judge model. Store the stamp with a result and compare it later to tell whether the result still applies. Episodes in `episodes.jsonl` gain an optional `resolved_models` list. Existing fields and older reports are unchanged.

See https://github.com/runtypelabs/rsim/blob/main/docs/debugging-runs.md#tell-which-versions-a-result-is-true-of for the shape and how each digest is computed.
