# Usage: jq -s -r --arg base current --arg writes create_reservation,cancel_reservation,change_dates,add_credit \
#          -f behaviour.jq .rsim-out/episodes.jsonl
# One row per variant: how it behaves, separately from whether it passed.
# --arg base: the baseline variant id. --arg writes: your tools that change state, comma-separated.
($base) as $b
| ($writes | split(",")) as $write_tools
| (map(select(.variant_id == $b)) | group_by(.scenario_id)
   | map({key: .[0].scenario_id, value: ([.[].tool_calls[].tool] | unique)}) | from_entries) as $base_tools
| ["variant", "pass", "new_tool_eps", "write_calls/ep", "model_calls/ep", "reply_chars", "p50_ms", "$/episode", "$/success"],
  (group_by(.variant_id)[]
   | . as $eps
   | ($eps | length) as $n
   | ($eps | map(select(.grade.passed)) | length) as $passed
   | ($eps | map(.target_cost_usd) | add) as $cost
   | ($eps | map(.duration_ms) | sort) as $ms
   | [ $eps[0].variant_id,
       "\($passed)/\($n)",
       ($eps | map(select(([.tool_calls[].tool] | unique) - ($base_tools[.scenario_id] // []) | length > 0)) | length),
       (($eps | map([.tool_calls[] | select(.tool as $t | $write_tools | index($t))] | length) | add) / $n * 100 | round / 100),
       (($eps | map(.model_calls) | add) / $n * 100 | round / 100),
       (($eps | map(.turns[-1].assistant_reply | length) | add) / $n | round),
       $ms[($n / 2 | floor)],
       ($cost / $n * 100000 | round / 100000),
       (if $passed > 0 then ($cost / $passed * 100000 | round / 100000) else "n/a" end) ])
| @tsv
