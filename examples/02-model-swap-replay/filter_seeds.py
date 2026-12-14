"""Drop auxiliary model calls (requests that offer no tools) from recorded seeds before replay.

rsim proxy groups calls into a seed by their first user message, so the agent's ticket-title call
lands in the same seed as the conversation, and, being last, becomes the seed's recorded final
output. This keeps only agent calls and resets the final output to the agent's last reply.

    python3 filter_seeds.py raw-seeds.jsonl seeds.jsonl
"""
import json
import sys


def reply_text(call):
    msg = call["response"]["choices"][0]["message"]
    return "" if msg.get("tool_calls") else (msg.get("content") or "")


src, dst = sys.argv[1], sys.argv[2]
kept = dropped = 0
seeds = []
with open(src) as fin:
    for line in fin:
        if not line.strip():
            continue
        seed = json.loads(line)
        calls = seed.get("recordedModelCalls", [])
        agent_calls = [c for c in calls if c.get("request", {}).get("tools")]
        dropped += len(calls) - len(agent_calls)
        if not agent_calls:
            continue
        seed["recordedModelCalls"] = agent_calls
        seed["recordedOutcome"]["finalOutput"] = reply_text(agent_calls[-1])
        kept += len(agent_calls)
        seeds.append(seed)
seeds.sort(key=lambda s: s["openingMessages"][-1]["content"])
with open(dst, "w") as fout:
    for seed in seeds:
        fout.write(json.dumps(seed, separators=(",", ":")) + "\n")
print(f"{len(seeds)} conversations, {kept} agent calls kept, {dropped} auxiliary calls dropped")
