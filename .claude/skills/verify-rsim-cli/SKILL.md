---
name: verify-rsim-cli
description: Drive the rsim CLI inside a browser wterm terminal simulator (real PTY, 24-bit truecolor, offline synthetic fixtures) or through pipes, verify filesystem side effects, and publish matched before/after PNG screenshots and MP4 walkthrough videos to pull requests. Use for PRs touching crates/rsim-cli/, table or summary formatting, CLI flags, exit codes, plan/diff/diagnose output, or --json output.
---

# Verify rsim CLI — drive the real CLI in `wterm`, then preview it on PRs

`rsim` prints wide multi-variant comparison tables, execution plans, paired diff summaries, simpack token diagnostics, and piped `--json` reports. Unit tests and headless exit-code checks prove data invariants, but they do not show how a real PTY renders columns, wrapping, box-drawing rules, or exit badges across wide and narrow terminals.

- **The lever** is `scripts/cli-sim/cli.mjs`: builds the local debug `rsim` binary (`target/debug/rsim`), bridges a real Python stdlib PTY into `@wterm/dom` inside Chromium, captures cropped `#sim-window` PNGs and optional MP4 walkthrough videos, asserts terminal text + ANSI restoration + exit code + filesystem side effects, and posts matched before/after previews to a PR.
- **The map** is `references/features/` beside this file; start at [`references/features/README.md`](./references/features/README.md).

Use this alongside `cargo xtask check` and `verify-rsim` (`scripts/control_rsim.py`).

## Launch

`rsim` is a short-lived CLI with no persistent server. Launch means install the simulator dependencies once, build the debug `rsim` binary, and let each `drive` or `serve` spin up its own isolated scratch directory and PTY:

```sh
npm --prefix scripts/cli-sim ci
./scripts/cli-sim/node_modules/.bin/playwright-core install chromium
node scripts/cli-sim/cli.mjs build
```

`build` puts `~/.cargo/bin` ahead of any other `cargo` on `PATH` so `rust-toolchain.toml` is honoured, runs `cargo build --locked`, stamps `target/.cli-sim-build-stamp`, and runs `doctor`. Ready when `doctor` exits `0` with `outcome: "ready"`.

To inspect a mapped scenario or a custom `rsim` command interactively in your own browser (watch output, click **Restart**, inspect wrapping):

```sh
node scripts/cli-sim/cli.mjs serve --scenario showcase-run
node scripts/cli-sim/cli.mjs serve --args "run examples/showcase.toml --plan --pricing-source none --no-cache" --cols 120 --rows 24
```

Open the `http://127.0.0.1:<port>` URL printed by `serve`. Stop with `Ctrl-C`; it terminates the PTY process group, closes the HTTP server, and deletes its scratch workspace.

Custom previews resolve relative inputs from the repository root and keep CLI-generated outputs in disposable storage. They disable run and regrade caching and reject explicit `--out`, `--out-dir`, and `--spec-out` overrides. Live proxying is not supported in previews. Run `rsim` directly when you intend to save or overwrite an output. Use only trusted custom specs and packs; the preview does not sandbox their hooks or targets.

## Doctor

```sh
node scripts/cli-sim/cli.mjs doctor
node scripts/cli-sim/cli.mjs doctor --json
```

Read-only. Checks Node ≥ 22.12, active `rustc` matching `rust-toolchain.toml`, `target/debug/rsim` present and newer than `crates/` + `Cargo.toml` + `Cargo.lock`, `python3` stdlib `pty`/`termios`, resolved `@wterm/dom` assets, Playwright Chromium, and (informational) `ffmpeg` and `gh` upload mode. Every failure prints a concrete remedy and exits `2`.

## Drive

```sh
node scripts/cli-sim/cli.mjs scenarios
node scripts/cli-sim/cli.mjs drive showcase-run --video --out target/verify-rsim-cli/preview
node scripts/cli-sim/cli.mjs drive showcase-run,saved-diff --label after --video --out target/verify-rsim-cli/preview --block
node scripts/cli-sim/cli.mjs drive all --video --out target/verify-rsim-cli/preview
```

Every run isolates `HOME`, sets `RSIM_OFFLINE=1` and `RSIM_PRICING_SOURCE=none`, writes `--out-dir` into a fresh temporary scratch directory, and passes `--no-cache` — it never mutates `.rsim-out/` or the user's cache. `--label` defaults to `after`, and `--block` prints the PR comment Markdown (including the `<!-- rsim-verification v1 -->` block) to stdout after driving. Exit `0` means every scenario met its assertions (including expected nonzero CLI exits like `saved-diff`'s exit `3`), `1` means an assertion failed, and `2` means verification was blocked.

### Known-bad controls

Every control injects a targeted fault and must exit `1` with its named assertion failing. Run controls into separate scratch directories, never the evidence directory you plan to publish:

```sh
node scripts/cli-sim/cli.mjs drive showcase-run --control missing-artifact --out target/verify-rsim-cli/ctrl-artifact
node scripts/cli-sim/cli.mjs drive narrow-run --control empty-screen --out target/verify-rsim-cli/ctrl-screen
node scripts/cli-sim/cli.mjs drive run-plan --control dry-run-wrote-files --out target/verify-rsim-cli/ctrl-dryrun
node scripts/cli-sim/cli.mjs drive saved-diff --control wrong-exit-code --out target/verify-rsim-cli/ctrl-exit
node scripts/cli-sim/cli.mjs drive headless-json --control ansi-in-json --out target/verify-rsim-cli/ctrl-ansi
node scripts/cli-sim/cli.mjs drive showcase-run --control cursor-hidden --out target/verify-rsim-cli/ctrl-cursor
```

## Evidence

`drive` writes into `--out DIR` (default `target/verify-rsim-cli/<timestamp>/`):

- `<label>.json` — manifest with `gitSha`, `gitBase`, `gitBranch`, `dirty`, `binaryFresh`, `binarySha256`, `binaryPath`, assertion verdicts, and capture list.
- `<label>-observations.json` — raw `wterm` text snapshots, raw ANSI transcripts, stderr, and filesystem side-effect readbacks.
- `<label>-<scenario>-result.png` — cropped `#sim-window` terminal screenshot.
- `<label>-<scenario>.mp4` (or `.webm` when `ffmpeg` is absent) — walkthrough recording when `--video` is passed.

### Before / after PR preview pair

1. Build the PR merge-base in a detached worktree (`cargo build --locked`), then drive the **same scenarios** as `before`:
   ```sh
   git worktree add --detach ../rsim-base origin/main
   (cd ../rsim-base && PATH="$HOME/.cargo/bin:$PATH" cargo build --locked)
   node scripts/cli-sim/cli.mjs drive showcase-run,run-plan,saved-diff,diagnose-pack \
     --label before --video \
     --binary ../rsim-base/target/debug/rsim \
     --out target/verify-rsim-cli/pr-preview
   git worktree remove ../rsim-base
   ```
2. Build and drive the PR branch `HEAD` as `after` into the **same** `--out` directory:
   ```sh
   node scripts/cli-sim/cli.mjs build
   node scripts/cli-sim/cli.mjs drive showcase-run,run-plan,saved-diff,diagnose-pack \
     --label after --video \
     --out target/verify-rsim-cli/pr-preview
   ```
3. Preview the generated PR comment locally (`--dry-run`), inspect `cli-evidence.comment.md`, then post to the PR:
   ```sh
   node scripts/cli-sim/cli.mjs publish-evidence target/verify-rsim-cli/pr-preview \
     --pr <N> --intended-change "<one sentence>" --dry-run
   node scripts/cli-sim/cli.mjs publish-evidence target/verify-rsim-cli/pr-preview \
     --pr <N> --intended-change "<one sentence>"
   ```

`publish-evidence` uses `gh pr comment --attach` on `gh >= 2.99` (inlining uploaded video URLs and filling `evidence:` URLs in the `<!-- rsim-verification v1 -->` block) and falls back to `refs/evidence/pr-<N>` via the GitHub git-data API on older `gh` or when `--upload ref` is passed.

Proof standards: every claim is backed by rendered screen text (`term.readText()`), raw ANSI transcript checks (`HIDE_CURSOR`/`SHOW_CURSOR`, scroll regions, zero ANSI in `--json`), real filesystem readbacks (`report.json`, `episodes.jsonl`, `report.html`, `.simpack.json`, or zero files written for `--plan`), and exact exit codes — never just exit 0.

## Cleanup

`drive` and `serve` automatically terminate only the PTY process group they started (`process.kill(-pid)` / `os.killpg`), close Chromium and the local HTTP server, and delete their temporary scratch workspace in `finally` blocks and signal handlers — while leaving `--out DIR` intact so evidence survives teardown. Never kill unrelated processes by name. Remove any temporary merge-base worktree with `git worktree remove <path>`.

## Helpers

- `node scripts/cli-sim/cli.mjs --help` — full CLI reference (`build`, `doctor`, `scenarios`, `serve`, `drive`, `publish-evidence`).
- `npm --prefix scripts/cli-sim test` — offline tests covering scenario assertions, known-bad controls, ANSI checks, verification blocks, PR comment generation, and preview isolation.

## Gotchas

- **`gh pr comment --attach` caps at 20 files.** Driving `all` with `--video` captures 5 screenshots + 5 videos per side (the 5 PTY scenarios; `headless-json` is piped and produces no screenshot/video), totaling 20 files for `before` + `after`. Pass `publish-evidence --labels <list>` or drive a focused scenario subset if you add more steps.
- **Toolchain pin.** If Homebrew `cargo` precedes `~/.cargo/bin` on `PATH`, a bare `cargo build` fails against `rust-toolchain.toml`. `scripts/cli-sim/cli.mjs build` automatically prepends `~/.cargo/bin`.
- **Stale binary.** `drive` and `serve` refuse to run when `crates/`, `Cargo.toml`, or `Cargo.lock` are newer than `target/debug/rsim` (exit `2`) unless `--allow-stale` is passed. Always run `node scripts/cli-sim/cli.mjs build` after editing Rust source.
- **Evidence under `target/`.** Default output lives under `target/verify-rsim-cli/`; pass `--out <other-dir>` if you plan to run `cargo clean`.
