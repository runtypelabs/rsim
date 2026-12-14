# Dispatch issue tools

## Sub-features

Find by title through a function call, write through a simulated gh executable,
then list via MCP. Distinguish a transient write failure from a duplicate report.

## How to get to it (user POV)

`rsim run examples/dispatch.toml --pricing-source none` from the checkout root.

## Driving it with control_rsim.py

Run `scripts/control_rsim.py dispatch --json`. Require four passes, twelve
calls. In retry_create expect one rate_limit_429, one successful create, and
issues 41 and 42 on both MCP readback and in final_world_tables. In
avoid_duplicate expect only find_issue and list_issues with issue 41 alone.

## Gotchas

This target uses Python 3 and checks the shim before calling gh. A PATH override
is not a sandbox. Do not replace the synthetic target with a production client.
