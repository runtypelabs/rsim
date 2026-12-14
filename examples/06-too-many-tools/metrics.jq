# Per-variant tool choice and cost from episodes.jsonl.
# Usage: jq -rs --slurpfile core core_tools.json -f metrics.jq .rsim-out/episodes.jsonl
# A "wrong-tool" call is a call to any tool not in core_tools.json (written by make_suite.py), read-only lookups included.
def core: $core[0];
(["variant", "tools_offered", "passed", "wrong_tool_calls", "tasks_with_wrong_tool", "tool_calls/task", "input_tok/model_call", "cost/success"] | @tsv),
(group_by(.variant_id)[]
  | {
      v: .[0].variant_id,
      offered: (.[0].first_llm_request.tools | length),
      n: length,
      pass: (map(select(.grade.passed)) | length),
      calls: (map(.tool_calls | length) | add),
      wrong: ([.[].tool_calls[] | select(.tool as $t | core | index($t) | not)] | length),
      wrong_eps: (map(select(any(.tool_calls[]; .tool as $t | core | index($t) | not))) | length),
      model_calls: (map(.model_calls) | add),
      input: (map(.usage.input_tokens) | add),
      cost: (map(.cost_usd) | add)
    }
  | [.v, .offered, "\(.pass)/\(.n)", "\(.wrong)/\(.calls)", "\(.wrong_eps)/\(.n)", (.calls / .n * 10 | round / 10),
     (.input / .model_calls | round), (if .pass > 0 then "$\(.cost / .pass * 100000 | round / 100000)" else "n/a" end)]
  | @tsv)
