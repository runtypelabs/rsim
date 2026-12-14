# Integrating an Existing Agent

You can adopt `rsim` incrementally without rewriting your agent or migrating to a new framework:

1. **Capture live traffic first (zero code changes).** Route your agent through `rsim proxy --out seeds.jsonl --spec-out draft.toml`, or convert OpenTelemetry (OTLP) and Runtype trace exports with `rsim import`. Run `rsim step-replay` to see where a candidate model or prompt picks a different next action.
2. **Drive your agent as a target.** Configure `[target]` as `http_endpoint`, `process_agent` (local worker pool), `cli_command`, or the built-in `native_agent` loop:

```toml
[target]
kind = "http_endpoint"
url = "http://127.0.0.1:8080/chat"

[llm]
kind = "open_ai" # or "anthropic", "google", "cloudflare_ai", "mock"
```

3. **Isolate only the side effects you care about.** Define tables and SQL-backed tools under `[world]` while leaving read-only or staging calls untouched.

```text
Agent ──(model calls)──▶ Local rsim proxy (capture / rewrite context) ──▶ Mock or live provider
  ├──(MCP / POST /tools/invoke)──▶ Local tool server ──▶ Fresh SQLite DB per episode
  ├──(mapped Python/Node/PATH)───▶ Local adapters ─────┘
  └──(unmapped calls)────────────▶ Real external tools and APIs (not sandboxed)
```

## Per-episode credentials and headers

Each episode gets a temporary local access token delivered on every turn and revoked when the episode ends. Long-lived agents should read the current turn's credentials instead of caching an earlier token.

| Target kind | How credentials and endpoints are passed |
| --- | --- |
| `cli_command` | Environment variables: `RSIM_TOOL_URL`, `RSIM_EPISODE_TOKEN`, `MCP_URL`, `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL` |
| `http_endpoint` | HTTP headers: `X-Rsim-Tool-Url`, `X-Rsim-Episode-Token`, `X-Rsim-Mcp-Url`, `X-Rsim-Openai-Base-Url`, `X-Rsim-Clock-Now` |
| `process_agent` | `X-Rsim-Tool-Url` header plus `episode_token` in the `/turn` JSON body |

## Calling simulated tools

Call the local tool server directly over HTTP or MCP, or use the zero-dependency [Python and Node adapters](../adapters/README.md) (`invoke` and `tool` in Python and Node; `shell`, `shims`, and `http_mock` in Python):

```http
POST /tools/invoke
Authorization: Bearer <episode-token>
Content-Type: application/json

{"name":"find_issue","args":{"title":"Export stalls on large invoices"}}
```

Responses:

- **HTTP `200` with `{"ok": true, "output": ..., "error": null}`**: tool succeeded.
- **HTTP `200` with `{"ok": false, ...}`**: blocked by a runtime guard, hit an injected fault, or execution failed (structured details live in `output`).
- **HTTP `4xx`**: malformed request or unknown/revoked token.

`/tools/invoke` and `/mcp` share the same rules, fault counters, recorded responses, and per-episode SQLite database — do not report those calls a second time from your agent.
