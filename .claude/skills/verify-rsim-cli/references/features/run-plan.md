# Dry-run execution plan (`run-plan`)

## Sub-features

- Previews the episode schedule (`scenarios × clusters × variants × trials`), local cache matches vs fresh work, per-variant breakdown, concurrency, judge/critical check counts, configured budgets, and statistical resolution warnings without executing any model calls.
- Guarantees that `--plan` creates no run artifacts in `--out-dir`.

## How to get to it (user POV)

```sh
rsim run examples/showcase.toml --plan --pricing-source none --no-cache
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive run-plan --video --out target/verify-rsim-cli/preview
```

Expected assertions:
- `exit-code`: exits `0`.
- `cursor-restored` & `terminal-restored`: terminal state restored before exit.
- `plan-summary`: screen renders `Execution plan (no calls):`, `4 episodes before stopping rules`, `baseline`, `policy_checked`, and `configured budgets:`.
- `dry-run-no-files`: scratch `--out-dir` remains completely empty (proves the dry run actually skipped persistence instead of trusting the flag name).

Known-bad control:
- `--control dry-run-wrote-files` -> must exit `1` failing `dry-run-no-files`.

## Gotchas

- Pass `--no-cache` so cached trials from any other run cannot alter `0 local cache matches, 4 fresh`.

## Source

- `crates/rsim-cli/src/main.rs` (`RunArgs::plan`)
- `examples/showcase.toml`
