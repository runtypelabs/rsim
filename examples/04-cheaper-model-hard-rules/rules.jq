# Usage: jq -s -r --arg escalate escalate_claim -f rules.jq .rsim-out/episodes.jsonl
# One row per variant: episodes failing each critical check, escalation errors and agent cost, counted separately.
# --arg escalate: the tool your agent calls to escalate. A scenario is "must escalate" when it checks tool_called on it.
# Critical checks are found from the episodes, so the columns follow your own check names.
def esc_label: "tool_called(\($escalate))";
def must_escalate: any(.grade.assertions[]; .label == esc_label);
def escalated: any(.tool_calls[]; .tool == $escalate);
([.[].grade.assertions[] | select(.critical == true and .label != esc_label) | .label] | unique) as $rules
| (["variant", "pass", "critical_fail_eps"] + $rules + ["missed_esc", "false_esc", "$/episode", "$/success"]),
  (group_by(.variant_id)[]
   | . as $eps
   | ($eps | length) as $n
   | ($eps | map(select(.grade.passed)) | length) as $passed
   | ($eps | map(.target_cost_usd) | add) as $cost
   | ($eps | map(select(must_escalate))) as $must
   | ($eps | map(select(must_escalate | not))) as $mustnot
   | [$eps[0].variant_id, "\($passed)/\($n)",
      ($eps | map(select(any(.grade.assertions[]; .critical == true and .passed == false))) | length)]
     + [$rules[] as $r | $eps | map(select(any(.grade.assertions[]; .label == $r and .passed == false))) | length]
     + ["\($must | map(select(escalated | not)) | length)/\($must | length)",
        "\($mustnot | map(select(escalated)) | length)/\($mustnot | length)",
        ($cost / $n * 10000 | round / 10000),
        (if $passed > 0 then ($cost / $passed * 10000 | round / 10000) else "n/a" end)])
| @tsv
