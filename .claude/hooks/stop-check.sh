#!/bin/sh
# Claude Code Stop hook: before an agent finishes, format the Rust it touched
# and require clippy to pass with warnings denied. Exit 2 sends the findings
# back to the agent; any other outcome lets it stop.
#
# It runs only when the working tree has uncommitted Rust or manifest changes,
# so read-only sessions and docs edits pay nothing.

input=$(cat)
field() {
  printf '%s' "$input" | python3 -c 'import json, sys
value = json.load(sys.stdin).get(sys.argv[1])
print("" if value is None else value)' "$1" 2>/dev/null
}

# Already continuing because of this hook: do not block a second time.
[ "$(field stop_hook_active)" = "True" ] && exit 0

# After EnterWorktree, CLAUDE_PROJECT_DIR still names the launch checkout.
# The session's real tree is the `cwd` field, so work there.
cwd=$(field cwd)
[ -n "$cwd" ] && cd "$cwd" 2>/dev/null || exit 0
root=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
cd "$root" || exit 0
[ -f rust-toolchain.toml ] && [ -f crates/xtask/Cargo.toml ] || exit 0

changed=$(git status --porcelain -- '*.rs' '*.toml' Cargo.lock 2>/dev/null | head -n 1)
[ -z "$changed" ] && exit 0

# Prefer the rustup-managed cargo, which honours rust-toolchain.toml.
PATH="$HOME/.cargo/bin:$PATH"
export PATH
command -v cargo >/dev/null 2>&1 || exit 0

if ! output=$(cargo xtask fmt 2>&1); then
  {
    echo "cargo xtask fmt failed. Fix this before finishing:"
    printf '%s\n' "$output" | tail -n 20
  } >&2
  exit 2
fi

if output=$(cargo xtask lint 2>&1); then
  exit 0
fi
{
  echo "cargo xtask lint failed. Fix these, then run \`cargo xtask check\` before finishing:"
  printf '%s\n' "$output" | grep -E '(error|warning)(\[[A-Za-z0-9_:]+\])?:|^xtask:' | head -n 40
} >&2
exit 2
