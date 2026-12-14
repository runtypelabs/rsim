---
name: verify-rsim
description: Verify rsim CLI runs, tool dispatch, retry behavior and static report regeneration with offline evidence, local LLM discovery, opt-in real inference and benchmarks. Use before reviewing CLI, simulator, adapter or report changes.
---

# Verify rsim

## Launch

From the Git checkout root on Linux or macOS with Python 3.9+, Git and Rust,
run `scripts/control_rsim.py build`. This uses the locked workspace and records
the local debug executable and checkout identity. Expect `"ok": true`.
No account, provider key, global rsim or persistent server is needed. Cargo
may need network on first build. The journeys use ephemeral loopback sockets.

## Doctor

`scripts/control_rsim.py doctor --json` checks the build stamp, Git revision,
working files (including nonignored untracked files), binary digest and version.
Rebuild after changing files or switching branches. Doctor does not bind ports
or prove loopback permission; use a local shell permitting localhost for the drive.

## Offer a local smoke test

When verifying interactively, run `scripts/control_rsim.py discover --json` to
look for local OpenAI-compatible catalogs. If the user named one engine, limit
discovery with `--provider` (for example `--provider omlx`). Skip discovery
entirely for offline-only work and CI. A port is a hint, not proof of identity.
If discovery reports `permission_denied`, request permission to read the
local settings and reach loopback. Empty results may also mean a sandbox
silently blocked the probe, not that no engine is installed.
Offer a short smoke test with the engine and a listed tool-capable model.
Without permission, **stop at the offer** and continue offline. Never start a
server, download a model, expose keys or substitute a cloud provider.

If the user already authorized local oMLX, including its configured credentials,
and discovery reports `auth_required`, run the following. Do not inspect or
paste any secret. Use an exact returned model ID in place of MODEL_ID.

```sh
scripts/control_rsim.py discover --provider omlx --use-omlx-key --json
scripts/control_rsim.py live --provider omlx --use-omlx-key --model MODEL_ID --confirm-live --json
```

For other engines omit the oMLX flag. If no suitable model is available,
report **not run** and the reason. Never count an offline pass as live evidence.
Read [live verification](references/features/live.md) for proof requirements,
separate benchmark permission and paid-provider limits.

## Offline drive

Review the [feature map](references/features/README.md) and the checked-in
synthetic targets first. The all action never discovers engines or calls a live provider. Run:

```sh
scripts/control_rsim.py --help
python3 -B -m unittest discover -s scripts -p control_rsim_test.py
scripts/control_rsim.py all --json
```

Use `showcase` or `dispatch` instead of `all` to isolate a failure. Both
drive the built CLI in new pseudo-terminals with cache disabled and rebuild
the resulting HTML. Independent drives may run concurrently against an
unchanged build. Do not edit or rebuild mid-drive.

## Evidence

Require exit 0, `ok: true`, the expected identity and all selected journeys.
Open the printed evidence directory. Inspect `manifest.json`, each command's
`.json.log` (argv, PID and status), `.stdout`, `.stderr`, `episodes.jsonl`,
`report.json`, `report.html` and `rebuilt.html`. Check calls and final rows
against the map, not just a process exit. Quote the manifest and untested
features in review; a dirty proof is local evidence, not CI for a commit.
On failure, use stderr and the first mismatched episode to diagnose before rerunning.

## Cleanup

Each short-lived command owns its socket and exits before the next one.
The example's temporary shim directory is scoped to the call. No daemon,
process-name kill or global PATH change is needed. Evidence remains under
`target/verify-rsim-*/`; archive it before `cargo clean`.
