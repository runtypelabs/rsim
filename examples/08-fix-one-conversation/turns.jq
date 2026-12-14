# Print each turn of one episode: the user's message, the reply, and the write-tool calls made in that turn.
# Usage: jq -r --arg v VARIANT --arg s SCENARIO --argjson t TRIAL --arg w 'WRITE_TOOL_REGEX' -f turns.jq .rsim-out/episodes.jsonl
select(.variant_id == $v and .scenario_id == $s and .trial == $t) | .tool_calls as $c | .turns as $u | range($u | length) as $i |
  ($c[(if $i > 0 then $u[$i - 1].tool_call_count_after_turn else 0 end):$u[$i].tool_call_count_after_turn]) as $mine |
  "[\($i)] user:   \($u[$i].user_message)\n    agent:  \($u[$i].assistant_reply | gsub("\n"; " ") | .[0:100])\n    writes: \([$mine[] | select(.tool | test($w)) | "\(.tool) \(.args)"] | join(", "))"
