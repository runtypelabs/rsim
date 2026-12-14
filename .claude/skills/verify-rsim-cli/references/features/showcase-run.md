# Showcase comparison table (`showcase-run`)

## Sub-features

- Multi-variant comparison table (`VARIANT`, `SCORED`, `UNSCORED`, `PASS`, `PASS^2`, `SOURCE MEAN [RANGE]`, `W / L / T`, `DIRECTION`, `COST`) with box-drawing separators.
- Control summary, paired comparison delta lines, metric deltas (`tool_calls`, `model_calls`, `cost_usd`, `latency_ms_per_turn`), observed/release/next blocks, evaluation scope, and warnings.
- Persisted output bundle (`report.json`, `episodes.jsonl`, `report.html`, and `.simpack.json` packs).

## How to get to it (user POV)

```sh
rsim run examples/showcase.toml --pricing-source none --no-cache
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive showcase-run --video --out target/verify-rsim-cli/preview
```

Expected assertions:
- `exit-code`: exits `0`.
- `cursor-restored` & `terminal-restored`: no leaked hidden cursor, scroll region, or pushed tab title.
- `comparison-table`: screen contains `rsim rsim-showcase`, table headers (`VARIANT`, `SCORED`, `PASS`, `DIRECTION`, `COST`), both arms (`Baseline` at `0.0%`, `Policy Checked` at `100.0%`), `2/0/0`, and `NO REGRESSION`.
- `release-and-scope`: screen contains `scope: 4 of 4 episodes ran end to end` and `release decision: not requested`.
- `artifacts-written`: scratch `--out-dir` holds `report.json` (`spec_name: "rsim-showcase"`, `completed_episodes: 4`), 4 lines in `episodes.jsonl`, `report.html`, and `packs/policy_checked_eligible_refund_t0.simpack.json`.

Known-bad controls:
- `--control missing-artifact` -> must exit `1` failing `artifacts-written`.
- `--control cursor-hidden` -> must exit `1` failing `cursor-restored`.

## Gotchas

- `rsim` renders a 124-column table header; `showcase-run` uses `132×38` so the table rule and opening notice fit cleanly without clipping the top line.
- Run IDs (`run_<hex>`) and wall-clock seconds change per run; assertions check stable headings and numeric outcomes rather than volatile IDs.

## Source

- `crates/rsim-cli/src/main.rs` (`Commands::Run`, `print_run_summary`)
- `examples/showcase.toml`
