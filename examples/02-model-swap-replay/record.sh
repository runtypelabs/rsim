#!/bin/sh
# Record the "production" agent through rsim proxy, then drop auxiliary calls.
# Needs AI_GATEWAY_API_KEY. Writes raw-seeds.jsonl (everything) and seeds.jsonl (agent calls only).
set -eu
cd "$(dirname "$0")"
: "${AI_GATEWAY_API_KEY:?export AI_GATEWAY_API_KEY first}"
MODEL="${MODEL:-anthropic/claude-sonnet-5.5}"

# Port 0: the OS picks a free port, so a second copy of this script cannot share the proxy.
rsim proxy --port 0 \
  --upstream https://ai-gateway.vercel.sh/v1 \
  --out raw-seeds.jsonl \
  --pricing-source none --pricing-file replay.toml \
  --budget-usd 2.00 > proxy.log 2>&1 &
PROXY_PID=$!
trap 'kill -INT "$PROXY_PID" 2>/dev/null || true' EXIT
for _ in 1 2 3 4 5 6 7 8 9 10; do
  BASE=$(sed -n 's#^rsim proxy listening on \(http://[^ ]*\)$#\1#p' proxy.log)
  [ -n "$BASE" ] && break
  kill -0 "$PROXY_PID" 2>/dev/null || { cat proxy.log; exit 1; }
  sleep 1
done
[ -n "$BASE" ] || { echo "rsim proxy did not start; see proxy.log" >&2; exit 1; }

# Each conversation runs exactly once (one trial). The agent itself is unchanged: it only
# reads OPENAI_BASE_URL, the way most OpenAI-compatible clients do.
OPENAI_BASE_URL="$BASE/v1" OPENAI_API_KEY="$AI_GATEWAY_API_KEY" \
  python3 agent.py --model "$MODEL" --conversations conversations.json > transcripts.jsonl

# SIGINT, not SIGKILL: the proxy writes the seeds file on graceful shutdown.
kill -INT "$PROXY_PID"
wait "$PROXY_PID" || true
trap - EXIT
grep -E '^\s*\[spend\]|^captured' proxy.log

python3 filter_seeds.py raw-seeds.jsonl seeds.jsonl
