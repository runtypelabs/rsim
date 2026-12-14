# Saved run diff (`saved-diff`)

## Sub-features

- Compares two saved `rsim run` output directories (`baseline` vs `policy_checked`) using paired cluster statistics.
- Communicates `insufficient evidence` and `release decision: abstained` with exit code `3` when the comparison has fewer than 6 independent sources / 10 comparable pairs.

## How to get to it (user POV)

```sh
rsim run examples/showcase.toml --pricing-source none --no-cache --out-dir seed-run
rsim diff seed-run seed-run --baseline-variant baseline --candidate-variant policy_checked
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive saved-diff --video --out target/verify-rsim-cli/preview
```

The driver seeds `seed-run` quietly inside a fresh scratch directory, then runs `rsim diff seed-run seed-run --baseline-variant baseline --candidate-variant policy_checked` inside `wterm` (`124×18`).

Expected assertions:
- `exit-code`: exits `3` (abstained / insufficient evidence).
- `cursor-restored` & `terminal-restored`: terminal state restored before exit.
- `diff-summary`: screen renders `diff baseline`, `vs policy_checked`, `0.0% -> 100.0%`, `W/L/T=2/0/0`, `insufficient evidence`, `release decision: abstained`, and `trials only the candidate passed:`.

Known-bad control:
- `--control wrong-exit-code` -> must exit `1` failing `exit-code`.

## Gotchas

- `saved-diff` runs with `cwd` set to the scratch directory and passes relative `seed-run` paths so the opening `diff baseline (seed-run) vs policy_checked (seed-run):` line stays deterministic and unwrapped across macOS and Linux.
- A nonzero exit `3` is the **passing** outcome for this scenario; exit `0` is a bug (false approval on one scenario).

## Source

- `crates/rsim-cli/src/main.rs` (`Commands::Diff`, `outcome_exit_code`)
- `examples/showcase.toml`
