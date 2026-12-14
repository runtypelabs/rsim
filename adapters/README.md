# Simulate a function or command

Use these source adapters in a trusted `cli_command` target. They require no dependencies
besides Python 3.9+ or Node 20+. Run [dispatch.toml](../examples/dispatch.toml) from
the repo root for an example that reads through a function, writes through a CLI and
checks the result through MCP.

## Keep the tool definition, replace execution

Import the adapter from the checkout or copy the relevant file alongside your target.
The examples use the repository root on Python’s import path, or a Node module in the root.

```python
from adapters.rsim import invoke, tool

issues = invoke("find_issue", title="Broken link")
execute = tool("find_issue")
assert execute({"title": "Broken link"}) == issues
```

```js
import { invoke, tool } from './adapters/rsim.mjs'

const issues = await invoke('find_issue', { title: 'Broken link' })
const execute = tool('find_issue')
```

Pass the callback a single object of arguments. Python calls are synchronous; Node calls
return a promise. Both return the JSON output or raise `ToolError` with the tool's
`message` and `output` (e.g. `output.status` in JavaScript for a simulated 429).
Transport failures are separate exceptions. The adapters use `RSIM_TOOL_URL` and
`RSIM_EPISODE_TOKEN` from the target process, contact loopback directly, never follow
redirects and never retry automatically.

## Interpret a model's command without a shell

```python
from adapters.rsim import shell

routes = {"gh issue create": "create_issue", "gh issue list": "list_issues"}
result = shell('gh issue create --title "Broken link"', routes)
```

Keep the mapping under your control. Only an exact mapped command followed by long
flags is accepted. This parser never runs an executable. It splits quoted words and
rejects unmapped commands, stdin mode, newlines and characters such as pipes, redirects,
dollar signs, parentheses, backticks, semicolons and ampersands even inside quotes.
Use `invoke` for unrestricted JSON values. Invalid syntax raises `ValueError`.

## Run an existing subprocess caller (POSIX)

```python
from adapters.rsim import shims
import subprocess

with shims(routes) as directory:
    subprocess.run([directory / "gh", "issue", "create", "--title", "Broken link"], check=True)
    subprocess.run([directory / "gh", "issue", "list"], check=True)
```

The context also prepends its temporary directory to process-wide `PATH` for callers
that look up `gh` by name. Use an executable temp filesystem. Wait for children before
leaving the context and do not overlap contexts across threads. Prefer the explicit path
above to prevent falling through to a real installed binary. **PATH is not a sandbox**:
absolute paths, other binaries, shell built-ins and network access remain real. Keep
production credentials out of the target and isolate untrusted code separately.

Both parsers turn `--team-id 42` or `--team-id=42` into `{"team_id":"42"}`. Flags
take string values and cannot repeat. A shim also accepts `--json-stdin` instead of
flags for a JSON argument object with nested or non-string values. Shims emit JSON
on stdout (exit 0), a JSON error on stderr for tool/transport failures (exit 1),
or a usage error on stderr for invalid flags or unmapped subcommands (exit 2).
They do not emulate a vendor's text formatting or fall back to the underlying CLI.

## Map a Python HTTP client

For clients that accept a urllib opener, inject this one instead of the network
opener. No global patch, listener or upstream connection is involved.

```python
from adapters.http_mock import mock_api
import json

api = mock_api({("GET", "https://support.invalid/issues"): "find_issue"})
with api.open("https://support.invalid/issues?title=Broken+link") as response:
    issue = json.load(response)
```

Routes match an exact method and URL without query or fragment. Query strings
and a JSON object body become arguments. Headers are not forwarded. Duplicate
query keys or collisions with the body raise HTTP 400, unmapped routes raise
404 and tool errors raise the simulated status (otherwise 500). Other clients
and the global urllib opener are unaffected.
