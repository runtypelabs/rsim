---
rsim: minor
---

Add `rsim run --events` to follow a run live. It prints one JSON object per line to stdout: when the run starts, as each episode finishes, when a variant is dropped or the budget runs out, and when the run ends, with the exit code, release status and report path. `--json` still prints one report at the end. See [Follow a run live](https://github.com/runtypelabs/rsim/blob/main/docs/ci-and-release-decisions.md#follow-a-run-live).
