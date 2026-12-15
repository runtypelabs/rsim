#!/usr/bin/env bash
set -euo pipefail
version=${VERSION:?}
packed=${1:?directory with platform/ and launcher/ tarballs}
registry=https://registry.npmjs.org
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

publish() {
  local tarball=$1 manifest name published digest status metadata
  metadata="$tmp/$(basename "$tarball").json"
  manifest=$(tar -xOf "$tarball" package/package.json) || return 1
  name=$(jq -er '.name' <<< "$manifest") || return 1
  [[ "$(jq -er '.version' <<< "$manifest")" = "$version" ]] || { echo "::error::$tarball is not version $version"; return 1; }
  status=$(curl -sS --retry 3 -o "$metadata" -w '%{http_code}' "$registry/${name/\//%2f}/$version") || return 1
  case "$status" in
    200)
      digest=$(openssl dgst -sha512 -binary "$tarball" | openssl base64 -A) || return 1
      published=$(jq -er '.dist.integrity' "$metadata") || return 1
      [[ "$published" = "sha512-$digest" ]] || { echo "::error::$name@$version already exists with different contents"; return 1; }
      echo "Already published: $name@$version (verified)"
      ;;
    404) npm publish "./$tarball" --access public --ignore-scripts --registry="$registry/" || return 1 ;;
    *) echo "::error::Unexpected registry response for $name: $status"; return 1 ;;
  esac
}

wait_until_served() {
  local tarball=$1 deadline=$2 name status
  name=$(tar -xOf "$tarball" package/package.json | jq -er '.name') || return 1
  while ((SECONDS < deadline)); do
    status=$(curl -sS --max-time 20 -o /dev/null -w '%{http_code}' "$registry/${name/\//%2f}/$version") || status=
    [[ "$status" = 200 ]] && return 0
    sleep "${SERVE_DELAY:-10}"
  done
  echo "::error::npm accepted $name@$version but does not serve it yet; re-run this job to publish the launcher"
  return 1
}

platforms=("$packed"/platform/*.tgz)
launchers=("$packed"/launcher/*.tgz)
[[ ${#platforms[@]} -eq 5 && ${#launchers[@]} -eq 1 ]] || { echo "::error::Expected five platform tarballs and one launcher"; exit 1; }

pids=()
for tarball in "${platforms[@]}"; do
  publish "$tarball" > "$tmp/$(basename "$tarball").log" 2>&1 &
  pids+=("$!")
done
failed=0
for i in "${!pids[@]}"; do
  wait "${pids[$i]}" || failed=1
  cat "$tmp/$(basename "${platforms[$i]}").log"
done
[[ "$failed" -eq 0 ]] || { echo "::error::A platform package failed, so the launcher was not published"; exit 1; }
# npm can take minutes to serve a new version, and a launcher without its platform package does not run.
deadline=$((SECONDS + ${SERVE_TIMEOUT:-900}))
for tarball in "${platforms[@]}"; do
  wait_until_served "$tarball" "$deadline"
done
publish "${launchers[0]}"
