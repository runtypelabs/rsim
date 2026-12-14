#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd -P)
version=${1:?version}
binaries=${2:?binary artifact directory}
out=${3:?output directory}
site=${4:?install host URL (e.g. https://get.runtype.com)}
site=${site%/}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "Invalid semver: $version" >&2; exit 1; }
[[ -s "$binaries/LICENSE.txt" ]] || { echo "Missing or empty LICENSE.txt in $binaries" >&2; exit 1; }
prefix="rsim/$version"
release="$out/$prefix"
mkdir -p "$release"
: > "$release/SHA256SUMS"
digest() {
  if command -v sha256sum >/dev/null; then sha256sum < "$1" | cut -d ' ' -f 1
  else shasum -a 256 < "$1" | cut -d ' ' -f 1; fi
}
cases=''
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  mkdir -p "$release/$target"
  cp "$binaries/rsim-$target/rsim" "$release/$target/rsim"
  hash=$(digest "$release/$target/rsim")
  printf '%s  %s/%s/rsim\n' "$hash" "$prefix" "$target" >> "$release/SHA256SUMS"
  cases+="    $target) expected='$hash' ;;"$'\n'
done
while IFS= read -r line; do
  if [[ "$line" = '@DIGESTS@' ]]; then
    printf '%s' "$cases"
  else
    line=${line//@VERSION@/$version}
    line=${line//@SITE@/$site}
    printf '%s\n' "$line"
  fi
done < "$root/install/install.sh.in" > "$release/install.sh"
cp "$binaries/LICENSE.txt" "$release/LICENSE.txt"
for file in install.sh LICENSE.txt; do
  hash=$(digest "$release/$file")
  printf '%s  %s/%s\n' "$hash" "$prefix" "$file" >> "$release/SHA256SUMS"
done
