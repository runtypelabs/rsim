# Releasing rsim

The [Release version bumps workflow](../.github/workflows/auto-release.yml)
detects a stable workspace version bump when a PR lands on protected `main`.
It waits for the merged commit's own main CI, creates `vX.Y.Z` at that exact
commit, and dispatches [Release](../.github/workflows/release.yml). This
publishes the GitHub Release and the staging installer, then the production
installer and public npm packages in parallel. GitHub Packages and the
downstream runner notification are off by default on this path. The automation uses
the job’s `GITHUB_TOKEN`, then
[explicitly dispatches](https://docs.github.com/en/actions/concepts/security/github_token#when-github_token-triggers-workflow-runs)
Release because a token-created tag does not trigger a push workflow.

**Do not push a stable tag to test a build.** A maintainer pushing one directly
takes the legacy tag-push path, which can publish to GitHub Packages and notify
the downstream runner.

## Maintain the Version Packages PR

Add a [changeset](../.changeset/README.md) to PRs with release-worthy changes.
The [Version Packages workflow](../.github/workflows/version-packages.yml) reads
the latest `main` after each merge and opens or refreshes one ready-for-review
PR named **Version Packages**. The largest pending bump wins. It updates the
Cargo workspace version and corresponding lockfile entries, moves existing
Unreleased notes and changesets into a new changelog section, and removes the
consumed changesets. Each refresh copies that release's changelog into the
PR description. The npm packager reads the Cargo version; there is no
separate npm version step.

The workflow does nothing without pending changesets. If you retract the last
changeset on main, close any stale Version Packages PR rather than merging it.
Do not edit or push to the generated `automation/version-packages` branch.
Update the changeset on main instead. The version workflow does not merge, tag,
or publish anything. Merging the generated version PR hands off to the
existing automatic Release workflow described above.

### Set up the PR identity

- For fully automatic PR checks, install a release GitHub App on **only
  `runtypelabs/rsim`** with **Contents: Read and write** and **Pull requests:
  Read and write** (plus the default metadata read access). Add the App ID and
  private key as repository Actions secrets `RELEASE_APP_ID` and
  `RELEASE_APP_PRIVATE_KEY`.
- Without those secrets, the workflow uses the built-in `GITHUB_TOKEN`. In
  **Settings → Actions → General** allow GitHub Actions to create pull requests.
  GitHub holds checks from token-created PR events for approval; select
  **Approve workflows to run** on the PR before merging. See the
  [GitHub token trigger rules](https://docs.github.com/en/actions/concepts/security/github_token#when-github_token-triggers-workflow-runs).
- To refresh the PR on demand, run **Version Packages** on `main` in Actions.
  To check pending notes locally without modifying files, run
  `python3 scripts/ci/rsim_version_packages.py` from the root (Python 3.11+).
  It prints the proposed version, or nothing if no changesets are pending.

## Rehearse without publishing

- [ ] Use the generated **Version Packages** PR, or check that a manual release
  changes the workspace Cargo.toml, matching Cargo.lock entries and CHANGELOG.md.
  Never replace an existing release.
- [ ] Run `cargo xtask ci` and the [offline journeys](../CONTRIBUTING.md#verify-the-cli-as-a-user).
- [ ] From Actions, run **Release** on the candidate branch with **dry_run**
  checked. Branch runs, prerelease versions and dry runs only build and pack.
  A dry run on an old tag uses that tag's workflow, not these safeguards.
- [ ] Inspect the five CLI artifacts, the Linux runner, `binary-licenses` and
  both `npm-tarballs-*` artifacts. Each registry gets five platform packages
  and one launcher pinned to those versions. The pack job installs the Linux
  x64 tarballs offline and checks the binary version and notices.
- [ ] On each supported platform, try the actual binary and the [calendar example](../docs/walkthroughs.md#quick-offline-check-calendar)
  from a clean directory. Expect exit 1 and an HTML report showing the extra edit.
  Check that no credentials or user configuration were required.

### Verify version detection without a tag

The detector just reads Git objects and Cargo files. Run it from a candidate
branch with Python 3.11 or newer:

```sh
python3 scripts/ci/rsim_auto_release.py detect "$(git merge-base origin/main HEAD)" "$(git rev-parse HEAD)"
```

An increasing stable version with matching workspace crate entries in
`Cargo.lock` prints the proposed tag; unchanged versions and prereleases print
nothing. For the same check in Actions, manually run **Release version bumps**
on the candidate branch with `before` set to the full base commit SHA. Manual
runs of this detector never wait for CI, create a tag, or dispatch a release.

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
  A maintainer sets it up once, confirming with 2FA:

  ```sh
  for target in '' -aarch64-apple-darwin -x86_64-apple-darwin -aarch64-unknown-linux-musl \
    -x86_64-unknown-linux-musl -x86_64-pc-windows-msvc; do
    npx npm@latest trust github "@runtypelabs/rsim$target" --repo runtypelabs/rsim \
      --file release.yml --env npm-production --allow-publish --yes
  done
  ```

  Check a package with `npx npm@latest trust list @runtypelabs/rsim`. Once this
  is set up, every stable release publishes to public npm, even while the
  repository is private. npm adds provenance only when the repository is public.

### Activate automatic releases once

After configuring the publishing environments and merging the automation,
make sure **Release** is enabled. If it is still disabled:

```sh
gh workflow enable release.yml --repo runtypelabs/rsim
```

This also enables the legacy stable tag-push path. Ensure any release-tag
ruleset allows the automation to create new version tags, without allowing
existing tags to be moved. Enabling Release does not publish a prior version.

## Ship and verify

- [ ] Merge the reviewed version PR and watch **Release version bumps** on
  `main`. Check the dispatched **Release** run, verify the release assets
  against `SHA256SUMS`, and confirm the production installer serves the
  new version. Check the runner deployment handoff only if requested.
- [ ] To publish manually from a reviewed existing stable tag, dispatch **Release**
  on that tag with **dry_run** unchecked. Leave **publish_github_packages**
  and **notify_core** unchecked unless those destinations are intended.
- [ ] For npm, approve only the intended release. The job publishes platforms
  first, then the launcher, and tests a registry install. On partial failure,
  retry **only the failed job** with the original artifacts. Existing public npm
  versions are skipped only if their SHA-512 matches. Stop on a mismatch.
- [ ] Check a clean anonymous install with `npx --yes @runtypelabs/rsim@latest --version`
  and rerun the quickstart. Announce only once
  the documented installers agree. For a bad release, publish a higher fixed
  version; the installer will not move backwards.

### Recover a stopped release

- If CI failed or was canceled when another PR merged, rerun CI for the
  original candidate SHA. Once it passes, rerun the failed jobs in the
  corresponding **Release version bumps** run.
- If Release was disabled, enable it and rerun the failed jobs in **Release
  version bumps**. A tag at the same SHA can resume if no publishing run or
  release exists; a tag at a different SHA is never changed. If tag creation
  is denied by GitHub, review tag permissions and use the manual process for
  the exact reviewed commit.
- If an existing Release run is in progress or succeeded, the automation does
  not dispatch a duplicate. If that run failed or was canceled, rerun failed
  jobs in **Release**, not a fresh publish. The original artifacts can matter
  if an immutable upload only partially succeeded.
