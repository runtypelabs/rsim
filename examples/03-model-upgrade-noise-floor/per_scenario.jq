# Usage: jq -s -r --arg base current --arg aa current_again --arg cand luna -f per_scenario.jq .rsim-out/episodes.jsonl
# --arg base / --arg aa: the two identical arms of your current model. --arg cand: the candidate variant id.
# Lists every scenario where the candidate or the A/A arms differ, and applies the decision rule:
#   HARD REGRESSION: both current arms pass every trial, the candidate fails every trial.
#   fixed:           both current arms fail every trial, the candidate passes every trial.
#   unstable:        the two current arms differ by half the trials or more, so the scenario is noise for this model.
#   better / worse:  the candidate's pass share against the pooled share of both current arms.
def passes($v): map(select(.variant_id == $v and .grade.passed)) | length;
def trials($v): map(select(.variant_id == $v)) | length;
group_by(.scenario_id)[]
| .[0].scenario_id as $s
| (passes($base)) as $b | (passes($aa)) as $a | (passes($cand)) as $c | (trials($base)) as $k
| select($b != $c or $a != $c)
| (if (($b - $a) | fabs) * 2 >= $k then "unstable: the A/A arms disagree"
   elif $b + $a == 2 * $k and $c == 0 then "HARD REGRESSION"
   elif $b + $a == 0 and $c == $k then "fixed"
   elif $c * 2 < $b + $a then "worse, not a hard regression"
   else "better" end) as $label
| "\($s)\t\($base) \($b)/\($k)\t\($aa) \($a)/\($k)\t\($cand) \($c)/\($k)\t\($label)"
