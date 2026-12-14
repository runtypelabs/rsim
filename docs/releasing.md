# Releasing rsim

Use the [Release workflow](../.github/workflows/release.yml). A stable tag can
publish binaries, change the live installer, publish to GitHub Packages and
notify the downstream runner deployment. **Do not push a stable tag to test a build.**

## Rehearse without publishing

- [ ] Pick a new version in the workspace Cargo.toml, update the workspace
  entries in Cargo.lock and move the relevant changelog notes under that version.
  Never replace an existing release.
- [ ] Run `cargo xtask ci` and the [offline journeys](../CONTRIBUTING.md#verify-the-cli-as-a-user).
- [ ] From Actions, run **Release** on the candidate branch with **dry_run**
  checked. Branch runs, prerelease versions and dry runs only build and pack.
  A dry run on an old tag uses that tag's workflow, not these safeguards.
- [ ] Inspect the five CLI artifacts, the Linux runner, `binary-licenses` and
  both `npm-tarballs-*` artifacts. Each registry gets five platform packages
  and one launcher pinned to those versions. The pack job installs the Linux
  x64 tarballs offline and checks the binary version and notices.
- [ ] On each supported platform, try the actual binary and the [calendar example](../README.md#quickstart)
  from a clean directory. Expect exit 1 and an HTML report showing the extra edit.
  Check that no credentials or user configuration were required.

## Before enabling publication

- [ ] Limit creation and modification of `v*` tags to release maintainers.
  Restrict the staging and production environments to release tags, require
  approval and keep signing and upload credentials in protected environments.
  Check the downstream runner is ready for this tag.
- [ ] For public npm, confirm ownership of the `@runtypelabs` scope and all six
  names in [the launcher manifest](../packages/rsim/package.json). If a new
  package needs a first publish, bootstrap from reviewed tarballs with a
  maintainer account and 2FA, platforms before launcher. Use a prerelease
  version and `--tag next --access public` for a preview, never `latest`.
- [ ] Configure [npm trusted publishing](https://docs.npmjs.com/trusted-publishers/)
  for **each** package: GitHub Actions, `runtypelabs/rsim`, `release.yml`,
  environment `npm-production`, direct `npm publish` allowed. Require approval
  for that GitHub environment. Do not add an npm token to the repository.
- [ ] Only after the repository is public, set the **repository variable**
  `RSIM_NPMJS_VERSION` to the exact intended version **without** the leading
  `v`. Leave it unset to skip public npm without disabling the other channels.

## Ship and verify

- [ ] Confirm the reviewed commit is on main and CI passed. Tag it `vX.Y.Z`
  matching the manifest. For a manual publish on a stable tag, uncheck **dry_run**.
  Leave **publish_github_packages** and **notify_core** unchecked unless those
  destinations are intended. Verify the release assets against `SHA256SUMS`,
  check the production installer and confirm the runner deployment handoff.
- [ ] For npm, approve only the intended release. The job publishes platforms
  first, then the launcher, and tests a registry install. On partial failure,
  retry **only the failed job** with the original artifacts. Existing public npm
  versions are skipped only if their SHA-512 matches. Stop on a mismatch.
- [ ] Check a clean anonymous install with `npx --yes @runtypelabs/rsim@latest --version`
  and rerun the quickstart. Remove the version variable. Announce only once
  the documented installers agree. For a bad release, publish a higher fixed
  version; the installer will not move backwards.
