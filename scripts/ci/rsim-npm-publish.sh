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
publish "${launchers[0]}"
