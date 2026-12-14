# Per-variant argument errors, tool calls and cost from episodes.jsonl.
# Usage: jq -rs -f metrics.jq .rsim-out/episodes.jsonl
# An "argument error" is a tool result with ok == false: here every one is the booking API rejecting an argument.
(["variant", "passed", "arg_errors", "episodes_with_error", "tool_calls/ep", "input_tok/model_call", "cost/ep"] | @tsv),
(group_by(.variant_id)[]
  | {
      v: .[0].variant_id,
      n: length,
      pass: (map(select(.grade.passed)) | length),
      errors: (map([.tool_calls[] | select(.ok == false)] | length) | add),
      eps_with_error: (map(select(any(.tool_calls[]; .ok == false))) | length),
      calls: (map(.tool_calls | length) | add),
      model_calls: (map(.model_calls) | add),
      input: (map(.usage.input_tokens) | add),
      cost: (map(.cost_usd) | add)
    }
  | [.v, "\(.pass)/\(.n)", .errors, "\(.eps_with_error)/\(.n)", (.calls / .n * 10 | round / 10),
     (.input / .model_calls | round), "$\(.cost / .n * 100000 | round / 100000)"]
  | @tsv)
