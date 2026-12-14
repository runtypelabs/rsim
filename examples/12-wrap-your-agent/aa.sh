#!/bin/sh
# A/A: run the unchanged agent twice straight to the gateway and once through rsim proxy.
set -eu
cd "$(dirname "$0")"
: "${AI_GATEWAY_API_KEY:?export AI_GATEWAY_API_KEY first}"
mkdir -p aa-runs

python3 aa.py run aa-runs/direct-1.jsonl
python3 aa.py run aa-runs/direct-2.jsonl

# Port 0: the OS picks a free port, so a second copy of this script cannot share the proxy.
rsim proxy --port 0 --upstream https://ai-gateway.vercel.sh/v1 \
  --out aa-runs/captured.jsonl --pricing-source none --pricing-file suite.toml \
  > aa-runs/proxy.log 2>&1 &
PROXY_PID=$!
trap 'kill -INT "$PROXY_PID" 2>/dev/null || true' EXIT
for _ in 1 2 3 4 5 6 7 8 9 10; do
  BASE=$(sed -n 's#^rsim proxy listening on \(http://[^ ]*\)$#\1#p' aa-runs/proxy.log)
  [ -n "$BASE" ] && break
  kill -0 "$PROXY_PID" 2>/dev/null || { cat aa-runs/proxy.log; exit 1; }
  sleep 1
done
[ -n "$BASE" ] || { echo "rsim proxy did not start; see aa-runs/proxy.log" >&2; exit 1; }
OPENAI_BASE_URL="$BASE/v1" python3 aa.py run aa-runs/proxied.jsonl
kill -INT "$PROXY_PID"
wait "$PROXY_PID" || true
trap - EXIT
grep -E '^\s*\[spend\]|^captured' aa-runs/proxy.log

python3 aa.py compare aa-runs/direct-1.jsonl aa-runs/direct-2.jsonl aa-runs/proxied.jsonl
