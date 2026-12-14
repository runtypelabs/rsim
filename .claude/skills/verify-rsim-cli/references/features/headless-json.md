# Headless piped JSON (`headless-json`)

## Sub-features

- Machine-readable `RunReport` JSON emitted directly to piped stdout (`--json`) without ANSI escape sequences on stdout or stderr.
- Agreement between piped stdout JSON and persisted `report.json`.

## How to get to it (user POV)

```sh
rsim run examples/showcase.toml --pricing-source none --no-cache --json | jq .
```

## Driving it with cli-sim

```sh
node scripts/cli-sim/cli.mjs drive headless-json --out target/verify-rsim-cli/preview
```

Unlike PTY scenarios, `headless-json` spawns `rsim` with `stdio: ['ignore', 'pipe', 'pipe']` (no PTY) so it proves real piped consumer behavior.

Expected assertions:
- `exit-code`: exits `0`.
- `clean-json`: zero ANSI escape sequences (`ESC[` / `ESC]`) on stdout or stderr, and stdout parses as valid JSON with `spec_name: "rsim-showcase"`, `completed_episodes: 4`, and 2 variants.
- `artifacts-match-stdout`: the full parsed `report.json` in scratch `--out-dir` matches the parsed stdout report. Formatting and object key order do not have to match.

Known-bad control:
- `--control ansi-in-json` -> must exit `1` failing `clean-json`.

## Gotchas

- Because `headless-json` runs through pipes with no browser terminal, it produces manifest and observation JSON entries rather than a PNG screenshot or video.

## Source

- `crates/rsim-cli/src/main.rs` (`OutputArgs::json`, `Commands::Run`)
- `examples/showcase.toml`
