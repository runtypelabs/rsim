#!/usr/bin/env bash
# Run once, by a human, after the loop stops. Never by the coding agent.
#
# 1. Verdict: the champion against the original baseline on the held-out suite, on the loop's model.
#    A fixed-horizon, fresh (--no-cache) comparison of ONE candidate, so rsim's release rule applies.
# 2. Control: the same two prompts on a stronger model, to check the change does not hurt it.
set -euo pipefail
cd "$(dirname "$0")"

RSIM="${RSIM:-rsim}"
MODEL="${MODEL:-openai/gpt-5-nano}"
STRONG="${STRONG:-anthropic/claude-haiku-5.5}"
BASELINE="${BASELINE:-candidates/c00-baseline.toml}"
BUDGET="${BUDGET:-1.00}"
CHAMPION="$(cat champion.txt)"
[ "$CHAMPION" != "$BASELINE" ] || { echo "confirm: the champion is still the baseline; nothing to confirm" >&2; exit 2; }

block() { # $1 = id, $2 = model, $3 = candidate file, $4 = is_baseline
  printf '\n[[variants]]\nid = "%s"\nname = "%s"\nmodel = "%s"\nis_baseline = %s\n' "$1" "$1" "$2" "$4"
  grep -v '^# description:' "$3"
}

verdict() {
  case "$1" in
    0) echo "APPROVED: rsim's release rule passed for the question in this run's [decision]" ;;
    1) echo "REGRESSION or failed checks: read the report before doing anything" ;;
    3) echo "NOT ENOUGH EVIDENCE: this is not a pass; the held-out set cannot confirm the gain" ;;
    *) echo "BROKEN RUN (exit $1): fix the error; no conclusion" ;;
  esac
}

run() { # $1 = label, $2 = model, $3 = decision table
  local spec=".confirm-$1.toml" out="runs/holdout-$1" code
  { cat suite.holdout.toml
    block baseline "$2" "$BASELINE" true
    block champion "$2" "$CHAMPION" false
    printf '\n%s\n' "$3"; } > "$spec"
  rm -rf "$out"
  echo "== $1 ($2) plan: $("$RSIM" run "$spec" --plan --pricing-source none --out-dir "$out" 2>&1 | grep '^  plan:' | tail -n 1 | sed 's/^  plan: //')"
  set +e
  "$RSIM" run "$spec" --no-cache --pricing-source none --budget "$BUDGET" --out-dir "$out" --no-html > "$out.txt" 2>&1
  code=$?
  set -e
  echo "== $1 ($2): $(grep '^rsim ' "$out.txt")"
  jq -r '.variants[] | "   \(.variant_id): \(.pass_rate * 100 | floor)% pass (\(.observed.passed)/\(.observed.scored))"' "$out/report.json"
  jq -r '.release | "   release: \(.status): \(.reason)"' "$out/report.json"
  echo "   exit $code: $(verdict "$code")"
  return 0
}

echo "champion: $CHAMPION"
run weak "$MODEL" "[decision]"
run strong "$STRONG" "[decision]
margin = 0.10"
