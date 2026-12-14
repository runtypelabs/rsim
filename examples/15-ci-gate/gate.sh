#!/usr/bin/env bash
# Agent regression gate: compare a candidate prompt with the baseline prompt and turn rsim's
# exit code and release.status into a merge decision.
#
#   ./gate.sh BASELINE_PROMPT CANDIDATE_PROMPT [extra rsim run flags, e.g. --max-scenarios 8]
#
# Env: RSIM (binary, default rsim), BUDGET (USD cap, default 0.50),
#      ON_INSUFFICIENT=fail|warn (default fail): what exit 3 does to the build.
# Exit: 0 merge, 1 blocked (regression or critical failure), 2 broken gate, 3 not enough evidence.
set -uo pipefail

RSIM="${RSIM:-rsim}"
BUDGET="${BUDGET:-0.50}"
ON_INSUFFICIENT="${ON_INSUFFICIENT:-fail}"
[ "$#" -ge 2 ] || { echo "usage: $0 BASELINE_PROMPT CANDIDATE_PROMPT [rsim run flags]" >&2; exit 2; }
baseline="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
candidate="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
shift 2
cd "$(dirname "$0")"

mkdir -p .gate
cp "$baseline" .gate/baseline.md && cp "$candidate" .gate/candidate.md || exit 2

# Free pre-flight: no model calls. A spec error fails here, before any spend.
if ! "$RSIM" run suite.toml --plan --json --pricing-source none --out-dir .rsim-out "$@" > .gate/plan.json 2> .gate/plan.err; then
  echo "GATE BROKEN (exit 2): the spec does not load. Nothing was run."
  cat .gate/plan.err
  exit 2
fi
jq -r '"pre-flight: \(.fresh_episodes) fresh episodes, \(.cache_matches) reused from cache, estimated fresh spend "
  + (if .estimated_fresh_cost_usd == null then "unknown (no cached trials of these cases to price from yet)"
     else "$\(.estimated_fresh_cost_usd)" end) + " (cap $'"$BUDGET"')"' .gate/plan.json

rm -f .rsim-out/report.json .rsim-out/episodes.jsonl
"$RSIM" run suite.toml --pricing-source none --budget "$BUDGET" --out-dir .rsim-out --quiet "$@" > /dev/null 2> .gate/run.err
code=$?
status="$(jq -r '.release.status // "missing"' .rsim-out/report.json 2>/dev/null || echo missing)"
reason="$(jq -r '.release.reason // ""' .rsim-out/report.json 2>/dev/null)"
summary="$(jq -r '[.variants[] | "\(.variant_id) \(.pass_rate * 100 | floor)%"] | join(", ")' .rsim-out/report.json 2>/dev/null)"
echo "rsim exit $code, release.status=$status ($summary)"
echo "reason: $reason"

case "$code:$status" in
  0:approved)
    echo "GATE PASS: the candidate is within the margin of the baseline."
    exit 0 ;;
  1:*)
    echo "GATE BLOCKED: regression or critical check failure. Do not merge."
    jq -r 'select(.variant_id == "candidate" and .grade.passed == false) | "  failed: \(.scenario_id): \([.grade.assertions[] | select(.passed == false) | .detail] | join("; "))"' .rsim-out/episodes.jsonl > .gate/failed.txt
    head -n 5 .gate/failed.txt
    [ "$(wc -l < .gate/failed.txt)" -le 5 ] || echo "  ... $(wc -l < .gate/failed.txt | tr -d ' ') failed episodes in all; see .gate/failed.txt"
    exit 1 ;;
  3:*)
    if jq -e '.budget_exhausted == true' .rsim-out/report.json > /dev/null 2>&1; then
      echo "NOT ENOUGH EVIDENCE: the budget ran out before the suite finished. Not a pass."
    else
      echo "NOT ENOUGH EVIDENCE: too few independent scenarios to approve. Not a pass."
    fi
    if [ "$ON_INSUFFICIENT" = warn ]; then
      echo "::warning::agent gate: insufficient evidence (allowed by ON_INSUFFICIENT=warn)"
      exit 0
    fi
    exit 3 ;;
  *)
    echo "GATE BROKEN (exit $code, release.status=$status): spec, runtime or scoring error. This is not a verdict on the change."
    cat .gate/run.err
    jq -r 'select(.error != null) | .error | tostring | .[0:300]' .rsim-out/episodes.jsonl 2>/dev/null | sort | uniq -c | head -n 3
    exit 2 ;;
esac
