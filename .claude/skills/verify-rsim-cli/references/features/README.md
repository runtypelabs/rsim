# CLI terminal preview feature map

Start with [Launch and Doctor](../../SKILL.md#launch) first. Every scenario below drives the locally built debug `rsim` binary (`target/debug/rsim`) completely offline (`RSIM_OFFLINE=1`, `RSIM_PRICING_SOURCE=none`, `--no-cache`) against checked-in synthetic fixtures under `examples/`.

## Scenarios

| Scenario | Mode | Geometry | Command | Feature page |
| --- | --- | --- | --- | --- |
| `showcase-run` | PTY (`wterm`) | `132×38` | `rsim run examples/showcase.toml --pricing-source none --no-cache` | [Showcase comparison table](showcase-run.md) |
| `narrow-run` | PTY (`wterm`) | `80×40` | `rsim run examples/showcase.toml --pricing-source none --no-cache` | [Narrow terminal run](narrow-run.md) |
| `run-plan` | PTY (`wterm`) | `124×16` | `rsim run examples/showcase.toml --plan --pricing-source none --no-cache` | [Dry-run execution plan](run-plan.md) |
| `saved-diff` | PTY (`wterm`) | `124×18` | `rsim diff seed-run seed-run --baseline-variant baseline --candidate-variant policy_checked` | [Saved run diff (abstained)](saved-diff.md) |
| `diagnose-pack` | PTY (`wterm`) | `124×16` | `rsim diagnose seed-run/packs/policy_checked_eligible_refund_t0.simpack.json` | [Simpack context diagnosis](diagnose-pack.md) |
| `headless-json` | Piped (`headless`) | — | `rsim run examples/showcase.toml --pricing-source none --no-cache --json` | [Headless piped JSON](headless-json.md) |

## Driving conventions

- Run one scenario: `node scripts/cli-sim/cli.mjs drive showcase-run --video --out target/verify-rsim-cli/preview`
- Run all scenarios: `node scripts/cli-sim/cli.mjs drive all --video --out target/verify-rsim-cli/preview --block`
- Preview live in a browser: `node scripts/cli-sim/cli.mjs serve --scenario showcase-run`
- Preview a custom subcommand with disposable output: `node scripts/cli-sim/cli.mjs serve --args "help"`

## Proof standards

- Every PTY scenario verifies exact exit code, rendered `wterm` text (`term.readText()`), cursor restoration (`ESC[?25l` -> `ESC[?25h`), scroll-region/tab-title restoration, and cropped `#sim-window` PNG capture.
- Side effects are verified directly on disk: `showcase-run` and `narrow-run` read back `report.json`, `episodes.jsonl`, `report.html`, and `packs/`; `run-plan` proves zero files were created in `--out-dir`; `headless-json` proves stdout matches `report.json` with zero ANSI escapes.
- Keep this map, `scripts/cli-sim/pure.mjs`, and `scripts/cli-sim/drive.mjs` updated together whenever CLI output headers, flags, exit codes, or summary wording change.
