#!/usr/bin/env bash
# Run candidate files against the dev suite in ONE multi-variant rsim run, next to the current champion,
# and append one row per variant to results.tsv. Keep/discard is a screening rule (record.py), not approval.
#
#   ./fanout.sh candidates/c01-foo.toml candidates/c02-bar.toml ...
#   ./fanout.sh                       # no candidates: measure the champion alone
#
# Fixed per experiment: the model (MODEL), the dev suite and its checks, trials, and the spend cap (BUDGET).
set -euo pipefail
cd "$(dirname "$0")"

RSIM="${RSIM:-rsim}"
MODEL="${MODEL:-openai/gpt-5-nano}"
BUDGET="${BUDGET:-0.60}"
CHAMPION="$(cat champion.txt)"

mkdir -p runs
round=$(( $(find runs -maxdepth 1 -name 'round-*' -type d | wc -l) ))
out="runs/round-$round"
spec=".fanout-spec.toml"

variant_block() { # $1 = candidate file, $2 = is_baseline
  local file="$1" id desc
  id="$(basename "$file" .toml)"
  desc="$(sed -n 's/^# description: //p' "$file" | head -n 1)"
  printf '\n[[variants]]\nid = "%s"\nname = "%s"\nmodel = "%s"\nis_baseline = %s\n' "$id" "$id" "$MODEL" "$2"
  grep -v '^# description:' "$file"
}

for c in "$@"; do
  case "$c" in candidates/*.toml) ;; *) echo "fanout: candidates must be files under candidates/: $c" >&2; exit 2 ;; esac
  [ -f "$c" ] || { echo "fanout: no such file: $c" >&2; exit 2; }
  [ "$c" != "$CHAMPION" ] || { echo "fanout: $c is already the champion" >&2; exit 2; }
done

{
  cat suite.dev.toml
  variant_block "$CHAMPION" true
  for c in "$@"; do variant_block "$c" false; done
  # With candidates, ask rsim for a decision with no margin: a candidate must beat the champion.
  [ "$#" -eq 0 ] || printf '\n[decision]\n'
} > "$spec"

mkdir -p "$out"
cp "$spec" "$out/spec.toml"
# One cache for every round. A rerun of a failed round reuses every episode that finished; errored ones run again.
[ -f runs/cache.sqlite ] && cp runs/cache.sqlite "$out/.rsim-cache.sqlite"

"$RSIM" run "$spec" --plan --pricing-source none --out-dir "$out" > "$out/plan.txt" 2>&1 || { cat "$out/plan.txt" >&2; exit 2; }
set +e
"$RSIM" run "$spec" --pricing-source none --budget "$BUDGET" --out-dir "$out" --no-html > "$out/summary.txt" 2>&1
code=$?
set -e
cp "$out/.rsim-cache.sqlite" runs/cache.sqlite 2>/dev/null || true
echo "$code" > "$out/exit_code"

if [ ! -f "$out/report.json" ] || [ "$code" -eq 2 ]; then
  cat "$out/summary.txt" >&2
  echo "fanout: rsim exited $code; nothing recorded. Fix the error before reading any numbers." >&2
  exit 2
fi

python3 record.py "$out" "$round" "$CHAMPION" "$code" "$@"
