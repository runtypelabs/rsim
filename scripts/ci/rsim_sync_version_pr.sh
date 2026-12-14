#!/usr/bin/env bash
set -euo pipefail

[[ ${GITHUB_ACTIONS:-} == true && ${GITHUB_REPOSITORY:-} == runtypelabs/rsim && ${GITHUB_REF:-} == refs/heads/main ]] ||
  { echo 'Version Packages may only be synchronized from runtypelabs/rsim main in Actions.' >&2; exit 1; }
version=${VERSION:?missing VERSION}
[[ "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] ||
  { echo 'Expected a stable version.' >&2; exit 1; }

repo=$GITHUB_REPOSITORY
branch=automation/version-packages
ref=refs/heads/$branch
marker='rsim-version-packages: generated'
base=$(git rev-parse HEAD)
git_remote() {
  git -c credential.helper= -c 'credential.helper=!gh auth git-credential' "$@"
}

remote=$(git_remote ls-remote --refs origin refs/heads/main "$ref")
main=$(awk '$2 == "refs/heads/main" { print $1 }' <<< "$remote")
if [[ "$main" != "$base" ]]; then
  echo 'Main advanced after checkout; the newer push will refresh Version Packages.'
  exit 0
fi
previous=$(awk -v ref="$ref" '$2 == ref { print $1 }' <<< "$remote")

prs=$(gh api --method GET "repos/$repo/pulls" \
  -f state=open -f base=main -f head="runtypelabs:$branch" -f per_page=2)
number=$(jq -er --arg repo "$repo" --arg branch "$branch" '
  if length == 0 then ""
  elif length == 1 and .[0].head.repo.full_name == $repo and .[0].head.ref == $branch
    and (.[0].body // "" | contains("<!-- rsim-version-packages -->")) then .[0].number
  else error("Refusing to change a PR not owned by the Version Packages workflow")
  end
' <<< "$prs")

if [[ -n "$previous" ]]; then
  git_remote fetch -q origin "$ref"
  if [[ "$(git rev-parse FETCH_HEAD)" != "$previous" ]]; then
    echo 'Version Packages branch changed during fetch; rerun to refresh it.' >&2
    exit 1
  fi
  if ! git show -s --format=%B "$previous" | grep -Fxq "$marker"; then
    echo 'Refusing to overwrite a hand-edited Version Packages branch.' >&2
    exit 1
  fi
fi

git add -A -- Cargo.toml Cargo.lock CHANGELOG.md .changeset
if git diff --cached --quiet; then
  echo "No version changes to stage for $version." >&2
  exit 1
fi
git diff --cached --check

if [[ -n "$previous" && "$(git rev-parse "$previous^")" == "$base" && "$(git rev-parse "$previous^{tree}")" == "$(git write-tree)" ]]; then
  echo "Version Packages for $version is already up to date."
else
  git -c user.name='github-actions[bot]' -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
    commit -m "chore: version packages ($version)" -m "$marker"
  main=$(git_remote ls-remote --refs origin refs/heads/main | awk '{ print $1 }')
  if [[ "$main" != "$base" ]]; then
    echo 'Main advanced during generation; the newer push will refresh Version Packages.'
    exit 0
  fi
  git_remote push --force-with-lease="$ref:$previous" origin "HEAD:$ref"
fi

if [[ -n "$number" ]]; then
  echo "Updated or retained Version Packages PR #$number."
  exit 0
fi

gh pr create --repo "$repo" --base main --head "$branch" --title 'Version Packages' --body "$(cat <<'MARKDOWN'
<!-- rsim-version-packages -->

This PR bumps the Cargo workspace version, updates workspace lockfile entries, and rolls pending changesets into the changelog. It refreshes as changes merge to main.

Review the proposed version and changelog before merging. Merging a stable version bump hands off to the Release version bumps workflow; this PR generator never tags or publishes.

To change the contents, update notes in `.changeset/` on main rather than editing this generated branch.
MARKDOWN
)"
