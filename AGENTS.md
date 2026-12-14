# Working in rsim

rsim is a local-first simulation harness for AI agents: a Rust workspace that ships the
`rsim` CLI and the `rsim-runner` HTTP service. This file lists the commands to run and
the traps to avoid. [CONTRIBUTING.md](CONTRIBUTING.md) covers pull requests.

## Commands

| Goal | Command |
|---|---|
| Gate before you finish a change | `cargo xtask check` (fmt check, clippy with warnings denied, all tests) |
| Everything CI runs | `cargo xtask ci` (adds rustdoc and `cargo deny`) |
| Type-check one crate while editing | `cargo check -p rsim-core` |
| Lint only | `cargo xtask lint` |
| Format | `cargo xtask fmt` |
| One test by name | `cargo nextest run -p rsim-core -E 'test(name_fragment)'` |
| One integration test module | `cargo nextest run -p rsim -E 'test(/^replay_cli::/)'` |
| End-to-end offline journeys | `scripts/control_rsim.py build && scripts/control_rsim.py all --json` |
| Replay fidelity and cost benchmark (offline) | `scripts/replay_benchmark.py offline --json` after the build above |
| CLI terminal simulation & PR preview | `node scripts/cli-sim/cli.mjs build && node scripts/cli-sim/cli.mjs drive all --video` |

`cargo xtask` is defined in `crates/xtask` and is the single definition that the Claude
Code stop hook and CI also call. If you change what "passing" means, change it there.

The full test suite takes about 11 seconds with [cargo-nextest](https://nexte.st)
(`cargo install --locked cargo-nextest`). Without it `cargo xtask test` falls back to
`cargo test`, which is several times slower.

## Layout

- `crates/rsim-core`: the engine (spec, scheduler, targets, intercept and proxy, graders, stats).
- `crates/rsim-cli`: the `rsim` binary (package name `rsim`) and the integration tests in `tests/`.
- `crates/rsim-report`: the single-file HTML report renderer.
- `crates/rsim-runner`: the hosted HTTP/NDJSON runner. Its deployment is managed downstream.
- `crates/xtask`: the task runner. No dependencies; keep it that way.
- `adapters/`, `packages/`, `scripts/`: Python and Node adapters, npm packaging, verification harness.

## Traps

- **Toolchain.** `rust-toolchain.toml` pins the compiler. Only a rustup-managed `cargo`
  reads it; a Homebrew or distro `cargo` ignores it. `cargo xtask` refuses to run when the
  active `rustc` is not the pinned version. Do not add `components` to
  `rust-toolchain.toml`: it breaks the musl release build.
- **`default-members` is only `rsim-cli`.** A bare `cargo build` or `cargo test` skips the
  runner and the other crates. Pass `--workspace`, or use `cargo xtask`.
- **Never build `--release` locally to check a change.** The release profile uses thin
  LTO with one codegen unit and takes minutes. A dev build proves the same thing.
- **New integration test files.** `crates/rsim-cli/tests/*.rs` compile as one binary
  (`tests/it.rs`). Add `mod <name>;` there for a new file, or its tests do not run; a
  guard test fails when one is missing.
- **Tests stay offline.** No test may need an API key or the network. When a test
  spawns the `rsim` binary, set `RSIM_PRICING_SOURCE=none` (or `RSIM_OFFLINE=1`) on the
  command; otherwise `rsim run` fetches a pricing catalog and reads the user's cache.
  Use the mock model, loopback sockets on port 0, and a temp directory per test.
- **Dependencies.** Every third-party crate is declared once in the root
  `[workspace.dependencies]` and inherited with `name.workspace = true`. Ask before adding
  a crate, and check the name on crates.io first: a near-miss name may be a squatted
  package. Never run a bare `cargo update`; use `cargo update -p <crate> --precise <version>`.
  rustls is the only TLS stack; `cargo deny` rejects OpenSSL and native-tls.
- **Lints.** Do not silence a lint with `#[allow]`. Fix the code, or use
  `#[expect(lint, reason = "...")]` so the suppression is flagged once it is stale; a
  suppression without a `reason` fails the build. Every `unsafe` block needs a
  `// SAFETY:` comment. Do not weaken or delete a test to make it pass.
- **No `unwrap()` outside tests.** Return the error with `?`, or use
  `expect("why this cannot fail")` for a real invariant. Lock a `Mutex` in `rsim-core`
  with `.locked()` (`crate::sync::LockExt`), which holds the poisoning policy in one place.
- **Visibility.** Items in the binary crates are `pub(crate)`, not `pub`.
- **Compatibility.** The CLI flags, spec format, report JSON and exit codes are a public
  contract. A change to `rsim-runner` needs a protocol note in the pull request.
- **Feature map lockstep.** A change to a public command, adapter, fixture or evidence
  field must update `.claude/skills/verify-rsim/references/features/` and the assertions
  in `scripts/control_rsim.py` in the same change. Use the `verify-rsim` skill.
- **Parallel worktrees.** Each worktree keeps its own `target/`. Do not point
  `CARGO_TARGET_DIR` or `build.target-dir` at a shared directory: agents then queue on
  one lock and can run each other's stale binaries. If cargo prints "Blocking waiting for
  file lock", wait. Never kill a cargo or rustc process you did not start.
- **Data.** Never put real customer data, recordings, provider keys or private traces
  in a test, fixture, issue or pull request. Use the synthetic inputs under `examples/`.
- **Rust comments.** Write clear code instead. Do not add comments, including doc comments,
  except a standalone `// SAFETY:` for unsafe code or `// INVARIANT:` for a non-obvious
  constraint. Give the reason on the same line (120 characters max). Leave unrelated
  comments alone. See [CONTRIBUTING.md](CONTRIBUTING.md#rust-comments).
