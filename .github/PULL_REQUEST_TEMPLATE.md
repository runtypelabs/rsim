<!--
Thanks for contributing to rsim! Please fill out the checklist below.
See CONTRIBUTING.md for the full workflow: https://github.com/runtypelabs/rsim/blob/main/CONTRIBUTING.md
-->

## What does this PR do?

<!-- A short description of the change and why it's needed. Link any related issue. -->

Closes #

## Type of change

- [ ] Bug fix
- [ ] New feature
- [ ] Documentation
- [ ] Tooling / CI

## Checklist

- [ ] `cargo xtask check` passes (fmt check, clippy with warnings denied, all tests)
- [ ] I added tests for new behavior, and they run offline with the mock model
- [ ] `CHANGELOG.md` updated if I changed CLI flags, the spec format, report JSON or exit codes, with any breaking change called out
- [ ] Feature map and `scripts/control_rsim.py` assertions updated if I changed a public command, adapter, fixture or evidence field
- [ ] Protocol note included below if I changed `rsim-runner`
- [ ] No real customer data, recordings, provider keys or private traces in the diff, fixtures or this description

## Tests run

<!-- Commands you ran and their results. For report or comparison changes, attach the synthetic report or the relevant report.json excerpt. -->
