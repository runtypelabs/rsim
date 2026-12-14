"""Dependency-free adapters for trusted rsim cli_command targets."""

import http.client
import json
import os
from pathlib import Path
import re
import shlex
import sys
import tempfile
from contextlib import contextmanager


class ToolError(Exception):
    def __init__(self, message, output):
        super().__init__(message)
        self.message = message
        self.output = output


def invoke(name, /, **args):
    """Invoke a simulated tool, including tools with a parameter named 'name'."""
    endpoint = re.fullmatch(r"http://127\.0\.0\.1:([0-9]+)/tools/invoke", os.getenv("RSIM_TOOL_URL", ""))
    token = os.getenv("RSIM_EPISODE_TOKEN")
    if not endpoint or not token:
        raise RuntimeError("Expected a local RSIM_TOOL_URL and RSIM_EPISODE_TOKEN from rsim")

    # Direct loopback only: never forward the episode token to a proxy or redirect.
    conn = http.client.HTTPConnection("127.0.0.1", int(endpoint[1]), timeout=30)
    try:
        conn.request("POST", "/tools/invoke", json.dumps({"name": name, "args": args}, allow_nan=False),
                     {"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
        response = conn.getresponse()
        if response.status != 200:
            raise RuntimeError(f"rsim returned HTTP {response.status}")
        data = json.load(response)
    finally:
        conn.close()

    if data["ok"] is not True:
        raise ToolError(data.get("error") or "tool failed", data.get("output"))
    return data["output"]


def tool(name):
    """Create a callback for a framework passing one argument dictionary."""
    return lambda args: invoke(name, **args)


@contextmanager
def shims(commands):
    """Temporarily shadow executable names in PATH for this process and its children."""
    if os.name != "posix":
        raise RuntimeError("rsim PATH shims require POSIX")
    routes = {}
    for command, name in commands.items():
        words = command.split()
        if not words or not all(re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*", w) for w in words):
            raise ValueError(f"invalid shim command: {command!r}")
        routes.setdefault(words[0], {})[" ".join(words[1:])] = name

    with tempfile.TemporaryDirectory(prefix="rsim-shims-") as directory:
        root = Path(directory).resolve()
        for binary, mapping in routes.items():
            path = root / binary
            launch = [sys.executable, "-I", "-S", str(Path(__file__).resolve()), json.dumps(mapping)]
            path.write_text('#!/bin/sh\nexec ' + shlex.join(launch) + ' "$@"\n')
            path.chmod(0o700)

        previous = os.environ.get("PATH")
        os.environ["PATH"] = str(root) + (os.pathsep + previous if previous else "")
        try:
            yield root
        finally:
            if previous is None:
                os.environ.pop("PATH", None)
            else:
                os.environ["PATH"] = previous


def shell(command, routes):
    """Interpret one allowlisted tool invocation without launching a process."""
    if re.search(r"[;&|<>()$`\r\n\x00]", command):
        raise ValueError("shell operators and expansions are not supported")
    name, args = _parse(routes, shlex.split(command))
    return invoke(name, **args)


def _parse(mapping, argv, *, allow_stdin=False):
    i = next((n for n, word in enumerate(argv) if word.startswith("-")), len(argv))
    if any(not word or " " in word for word in argv[:i]):
        raise ValueError("invalid command word")
    name = mapping.get(" ".join(argv[:i]))
    if not name:
        raise ValueError("unmapped subcommand")
    if allow_stdin and argv[i:] == ["--json-stdin"]:
        args = json.load(sys.stdin)
        if not isinstance(args, dict):
            raise ValueError("expected a JSON object")
        return name, args

    args = {}
    while i < len(argv):
        flag, eq, value = argv[i].partition("=")
        i += 1
        if flag == "--json-stdin":
            raise ValueError("unsupported --json-stdin usage")
        if not re.fullmatch(r"--[a-zA-Z_][a-zA-Z0-9_-]*", flag):
            raise ValueError("expected --flag value or --json-stdin")
        key = flag[2:].replace("-", "_")
        if key in args:
            raise ValueError(f"duplicate flag: {flag}")
        if not eq:
            if i == len(argv) or argv[i].startswith("--"):
                raise ValueError(f"missing value for {flag}")
            value = argv[i]
            i += 1
        args[key] = value
    return name, args


def _main():
    try:
        name, args = _parse(json.loads(sys.argv[1]), sys.argv[2:], allow_stdin=True)
    except ValueError as exc:
        print(json.dumps({"error": str(exc)}), file=sys.stderr)
        return 2
    try:
        print(json.dumps(invoke(name, **args)))
    except ToolError as exc:
        print(json.dumps({"error": exc.message, "output": exc.output}), file=sys.stderr)
        return 1
    except (RuntimeError, ValueError, OSError, http.client.HTTPException) as exc:
        print(json.dumps({"error": str(exc)}), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(_main())
