#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd -P)
version=${1:?version}
binaries=${2:?binary artifact directory}
out=${3:?output directory}
registry=${4:?--public or --npmjs}
case "$registry" in
  --public|--npmjs) ;;
  *) echo "Invalid registry option: $registry" >&2; exit 1 ;;
esac

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir -p "$out"
mkdir "$out/platform" "$out/launcher"
generator="$root/scripts/rsim-npm-package.mjs"
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl x86_64-pc-windows-msvc; do
  file=rsim
  case "$target" in *windows*) file=rsim.exe ;; esac
  node "$generator" platform --target "$target" --binary "$binaries/rsim-$target/$file" \
    --version "$version" "$registry" --out "$scratch/$target"
  cp "$binaries/LICENSE.txt" "$scratch/$target/LICENSE"
  npm pack "$scratch/$target" --ignore-scripts --pack-destination "$out/platform"
done
node "$generator" launcher --version "$version" "$registry" --out "$scratch/launcher"
npm pack "$scratch/launcher" --ignore-scripts --pack-destination "$out/launcher"
tarballs=("$out"/platform/*.tgz "$out"/launcher/*.tgz)
test "${#tarballs[@]}" -eq 6
