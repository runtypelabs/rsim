#!/usr/bin/env bash
set -euo pipefail
version=${VERSION:?}
bucket=${BUCKET:?}
[[ "$bucket" = runtype-cli-dist-staging || "$bucket" = runtype-cli-dist-production ]] || {
  echo "Refusing unexpected bucket: $bucket" >&2
  exit 1
}
layout_dir=${LAYOUT_DIR:-layout}
prefix="rsim/$version"
cd "$layout_dir"
sha256sum -c "$prefix/SHA256SUMS"
verify_signature() { minisign -Vm "$prefix/SHA256SUMS" -x "$1" -P "${PUBLIC_KEY:?}"; }
verify_signature "$prefix/SHA256SUMS.minisig"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
s3() { aws s3api --endpoint-url "https://${R2_ACCOUNT_ID:?}.r2.cloudflarestorage.com" "$@"; }
get() {
  if s3 get-object --bucket "$bucket" --key "$1" "$tmp/old" > "$tmp/meta" 2> "$tmp/error"; then return 0; fi
  if grep -Fq '(NoSuchKey)' "$tmp/error"; then return 1; fi
  cat "$tmp/error" >&2; exit 1
}
put() {
  local key=$1 body=$2 type=$3 cache=$4; shift 4
  s3 put-object --bucket "$bucket" --key "$key" --body "$body" --content-type "$type" --cache-control "$cache" "$@" > /dev/null
}
immutable() {
  if get "$1"; then
    if [[ "$1" = *.minisig ]]; then verify_signature "$tmp/old"; else cmp "$2" "$tmp/old"; fi
  else
    put "$1" "$2" "$3" 'public, max-age=31536000, immutable' --if-none-match '*'
  fi
}

printf '{"reserved":"rsim"}\n' > "$tmp/claim"
immutable rsim/cli.json "$tmp/claim" application/json
for file in "$prefix"/*/rsim; do immutable "$file" "$file" application/octet-stream; done
for file in "$prefix"/{LICENSE.txt,SHA256SUMS,SHA256SUMS.minisig,install.sh}; do immutable "$file" "$file" 'text/plain; charset=utf-8'; done

should_advance() {
  node -e '
    const [cur, next] = process.argv.slice(1);
    const parse = (v) => {
      const [core, pre = ""] = v.split("-", 2);
      return { nums: core.split(".").map(Number), pre };
    };
    const a = parse(cur), b = parse(next);
    for (let i = 0; i < 3; i++) {
      if (b.nums[i] !== a.nums[i]) { console.log(b.nums[i] > a.nums[i] ? "yes" : "no"); process.exit(0); }
    }
    if (!a.pre && b.pre) console.log("no");
    else if (a.pre && !b.pre) console.log("yes");
    else console.log(b.pre > a.pre ? "yes" : "no");
  ' "$1" "$2"
}

condition=(--if-none-match '*')
if get rsim; then
  current=$(jq -er '.Metadata.version' "$tmp/meta")
  if [[ "$current" = "$version" ]]; then cmp "$prefix/install.sh" "$tmp/old"; exit 0; fi
  if [[ "$(should_advance "$current" "$version")" != yes ]]; then
    echo "The rsim installer already serves $current; refusing to move it back to $version" >&2; exit 1
  fi
  condition=(--if-match "$(jq -er '.ETag' "$tmp/meta")")
fi
put rsim "$prefix/install.sh" 'text/plain; charset=utf-8' 'public, max-age=60' --metadata "version=$version" "${condition[@]}"
