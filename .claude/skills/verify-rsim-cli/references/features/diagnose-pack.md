# Simpack context diagnosis (`diagnose-pack`)

## Sub-features

- Per-box estimated context token accounting (`system`, `tool_schemas`, `user_messages`, `assistant_messages`, `tool_outputs`) with percentage shares and item counts.
- Observed input token usage and prompt cache read percentage.
- KV-cache prefix lint findings (`tool_schema_bloat`, etc.).

## How to get to it (user POV)

```sh
rsim run examples/showcase.toml --pricing-source none --no-cache --out-dir seed-run
rsim diagnose seed-run/packs/policy_checked_eligible_refund_t0.simpack.json
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive diagnose-pack --video --out target/verify-rsim-cli/preview
```

The driver seeds `seed-run` inside a fresh scratch directory, then runs `rsim diagnose seed-run/packs/policy_checked_eligible_refund_t0.simpack.json` inside `wterm` (`124×16`).

Expected assertions:
- `exit-code`: exits `0`.
- `cursor-restored` & `terminal-restored`: terminal state restored before exit.
- `diagnose-boxes`: screen renders `diagnose `, `variant=policy_checked`, `scenario=eligible_refund`, `context boxes:`, and all five box names (`system`, `tool_schemas`, `user_messages`, `assistant_messages`, `tool_outputs`).
- `prefix-lint`: screen renders `kv-cache prefix lint`.

## Gotchas

- Episode IDs (`ep_<hex>`) vary per run; assertions verify the stable variant, scenario, box names, and lint heading.

## Source

- `crates/rsim-cli/src/main.rs` (`Commands::Diagnose`)
- `examples/showcase.toml`
