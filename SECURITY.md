# Security Policy

## Supported versions

| Version | Supported |
|---------|-----------|
| Latest  | Yes       |

## Reporting a vulnerability

Please do **not** open a public GitHub issue for security vulnerabilities.

Instead, use [GitHub's private security advisory feature](https://github.com/runtypelabs/rsim/security/advisories/new) to report the issue confidentially, or email **security@runtype.com**. Include a description, reproduction steps and the affected versions.

We aim to acknowledge reports within 48 hours and will keep you updated as we investigate and resolve the issue.

## Running rsim safely

`rsim` is not a sandbox. Review any spec, hook, command target or imported recording before running it: `cli_command` and `process_agent` targets, `exec` checks and `wire_hook` scripts execute locally even when the model is mocked, and live targets can call external tools and spend money.

Reports and saved episodes may contain prompts, tool results and credentials echoed by an agent. Redact them before sharing a reproduction.
