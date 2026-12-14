# Which argument was wrong in each rejected call, per variant (a call can have several).
# Usage: jq -rs -f errors.jq .rsim-out/episodes.jsonl
# To adapt: edit `checks` only. Each entry is [column name, true when this argument is wrong]; `.` is the call's args.
def checks: [
  ["room_not_an_id",  (has("room") and ((.room | tostring) | test("^[A-Z]{3}-[0-9]{3}$") | not))],
  ["start_format",    (has("start") and ((.start | tostring) | test("^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}$") | not))],
  ["duration_unit",   (has("duration") and ((.duration | tonumber? // 0) as $d | $d % 15 != 0 or $d < 15))],
  ["layout_spelling", (has("layout") and ((.layout | tostring) | IN("boardroom", "u_shape", "classroom", "theatre", "cabaret", "hollow_square") | not))]
];
def names: [({} | checks[] | .[0]), "other"];
def problems: [checks[] | select(.[1]) | .[0]] | if length == 0 then ["other"] else . end;
(["variant"] + names | @tsv),
(group_by(.variant_id)[]
  | (.[0].variant_id) as $v
  | [.[].tool_calls[] | select(.ok == false) | .args | (if type == "object" then . else {} end) | problems[]] as $found
  | [$v] + [names[] as $n | $found | map(select(. == $n)) | length]
  | @tsv)
