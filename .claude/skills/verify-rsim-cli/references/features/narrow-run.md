# Narrow terminal run (`narrow-run`)

## Sub-features

- Renders the `rsim run examples/showcase.toml` comparison summary inside a standard 80-column terminal (`80×40`) so reviewers can see how tables, metric deltas, and release lines wrap on narrow panes.

## How to get to it (user POV)

Resize a terminal to 80 columns and run:

```sh
rsim run examples/showcase.toml --pricing-source none --no-cache
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive narrow-run --video --out target/verify-rsim-cli/preview
```

Expected assertions:
- `exit-code`: exits `0`.
- `cursor-restored` & `terminal-restored`: terminal state restored before exit.
- `narrow-output`: screen renders `rsim-showcase`, `Baseline`, `Policy Checked`, `NO REGRESSION`, and `release decision: not requested`.
- `artifacts-written`: scratch `--out-dir` contains `report.json` (`completed_episodes: 4`) and 4 episode rows in `episodes.jsonl`.

Known-bad control:
- `--control empty-screen` -> must exit `1` failing `narrow-output`.

## Gotchas

- Because the comparison table is wider than 80 columns, lines wrap naturally inside the `80×40` PTY; inspect the PNG screenshot directly when evaluating formatting or table-width changes.

## Source

- `crates/rsim-cli/src/main.rs` (`Commands::Run`, `print_run_summary`)
- `examples/showcase.toml`
