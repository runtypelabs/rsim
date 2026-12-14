# Contributing to rsim

Thanks for your interest in contributing! Everyone taking part is expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Ways to contribute

rsim is early and its interfaces are still changing quickly, so the most useful contributions are small and concrete:

- **Bug reports** with a minimal synthetic spec. See [Reporting bugs](#reporting-bugs).
- **Fixes and focused features**: open a pull request against `main`. For anything that changes CLI flags, the spec format, report JSON or exit codes, open an issue first so we can agree on the shape.
- **Examples and docs**: a new worked example under [`examples/`](examples/README.md) or a correction to the guides in [`docs/`](docs/).

## Submitting changes

1. Fork the repo and create a branch from `main`.
2. Make your changes and make sure `cargo xtask check` passes.
3. Add a [changeset](.changeset/README.md) for changes that should appear in release notes.
4. Open a pull request against `main` and fill in the template. See [Pull requests](#pull-requests) for what we look for.

## Build and test

Requires the Rust version pinned in `rust-toolchain.toml`, installed through rustup so the pin is honoured. The workspace is self-contained.

```sh
cargo xtask check   # fmt check, clippy with warnings denied, all tests
cargo xtask ci      # the above plus rustdoc and cargo-deny: everything CI runs
```

`cargo xtask` lives in `crates/xtask` and is the one definition of these checks; CI and the Claude Code stop hook call it too. Tests run under [cargo-nextest](https://nexte.st) when it is installed and fall back to `cargo test`. `cargo xtask ci` also needs [cargo-deny](https://embarkstudios.github.io/cargo-deny/). [AGENTS.md](AGENTS.md) lists the commands and the traps to avoid.

The default workspace member is `rsim-cli`, so `cargo build` alone does not build the hosted runner. Use `cargo build --workspace --locked` when changing shared crates.

## Try a change end to end

The fixtures directly under `examples/` (such as `showcase.toml`) run offline with the mock model:

```sh
cargo run --locked -- run examples/showcase.toml --pricing-source none
```

It writes `.rsim-out/report.html` and `episodes.jsonl`. Add or change a fixture when you add behavior, and keep the mock paths free of API keys and network access.

The numbered directories under `examples/` are worked examples that call live models and need a key; [`examples/README.md`](examples/README.md) lists them. No test may depend on them. When you change one, rerun its README from top to bottom and refresh the captured output in its `expected/` directory.

## Architecture

[ARCHITECTURE.md](ARCHITECTURE.md) maps the crates and the `rsim-core` modules, traces a run through them, and lists the rules that hold across the code. Update it when a change moves a responsibility.

## Rust comments

Prefer clearer names or smaller functions to comments. Do not add prose, commented-out code,
trailing comments, block comments, or doc comments. The only exceptions are standalone
`// SAFETY: ...` and `// INVARIANT: ...` lines explaining why an unsafe operation is valid
or what non-obvious condition must hold. Keep each to 120 characters including the tag.
Use explicit clap help attributes for new CLI help. Do not remove unrelated existing comments.

`cargo xtask lint` checks changed and untracked Rust files against `HEAD`. CI compares
against the pull request base or the previous push. To check a branch locally, run
`RSIM_COMMENT_BASE=origin/main cargo xtask lint`.

## Pull requests

- Keep the CLI, spec format, report JSON and exit codes backwards compatible unless the change is explicitly breaking. Call out breaking changes in the PR and in `CHANGELOG.md`.
- Include the tests you ran. For report or comparison changes, attach the synthetic report or the relevant `report.json` excerpt.
- Never include real customer data, recordings, provider keys or private traces in a PR, issue or test fixture. Use the synthetic inputs under `examples/` or build a minimal reproduction.
- The hosted runner is part of this workspace but its deployment is managed downstream. Changes to `rsim-runner` need a matching protocol note in the PR.

## Reporting bugs

Open an issue with the rsim version (`rsim --version`), operating system, the command you ran, and a minimal synthetic spec or fixture. For anything that may be security-sensitive, follow [SECURITY.md](SECURITY.md) instead.

## Verify the CLI as a user

On macOS or Linux (Python 3.9+, Git, Rust and loopback), run:

```sh
scripts/control_rsim.py build
scripts/control_rsim.py doctor
scripts/control_rsim.py all --json
```

The [verification skill](.claude/skills/verify-rsim/SKILL.md) maps the public commands to
their checks. The offline CI job keeps the two synthetic runs and rebuilt reports as
`offline-cli-evidence`. Include the manifest summary in your PR and name untested paths.
Update the [feature map](.claude/skills/verify-rsim/references/features/README.md) when
a public command, tool interface, fixture or evidence field changes.

To measure what `rsim fork` saves and which regressions it misses, run
`scripts/replay_benchmark.py offline --json` after the build. It uses only the mock model
and the synthetic tasks in [examples/replay-benchmark](examples/replay-benchmark/README.md);
its [verification page](examples/replay-benchmark/VERIFY.md) lists what to check.

For an optional real-model smoke test, run `scripts/control_rsim.py discover --json`.
This queries local model catalogs without inference. Follow the
[live verification guide](.claude/skills/verify-rsim/references/features/live.md)
to opt in to a single synthetic shipment lookup or a multi-interface benchmark.
Neither is part of `all` or CI.

Maintainers: see the [release checklist](docs/releasing.md) for packaging and publication.
