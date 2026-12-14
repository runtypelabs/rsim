import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
import subprocess
import threading
import unittest
from unittest.mock import patch

from rsim import ToolError, invoke, shell, shims, tool


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append((self.path, self.headers.get("Authorization"), data))
        if data["name"] == "redirect":
            self.send_response(307)
            self.send_header("Location", "/unexpected")
            self.end_headers()
            return

        ok = data["name"] == "create_issue"
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({
            "ok": ok, "output": data["args"] if ok else {"status": 429},
            "error": None if ok else "rate limited",
        }).encode())

    def log_message(self, *args):
        pass


class Adapters(unittest.TestCase):
    def setUp(self):
        server = HTTPServer(("127.0.0.1", 0), Handler)
        self.calls = server.calls = []
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        env = patch.dict(os.environ, RSIM_TOOL_URL=f"http://127.0.0.1:{server.server_port}/tools/invoke",
                         RSIM_EPISODE_TOKEN="test", HTTP_PROXY="http://127.0.0.1:1", NO_PROXY="")
        env.start()
        self.addCleanup(env.stop)

    def test_function(self):
        args = {"name": "lost order", "labels": ["billing"]}
        self.assertEqual(tool("create_issue")(args), args)
        self.assertEqual(self.calls, [("/tools/invoke", "Bearer test", {"name": "create_issue", "args": args})])
        with self.assertRaises(ToolError) as caught:
            invoke("list_issues")
        self.assertEqual(caught.exception.output, {"status": 429})

    def test_no_redirect_or_nonlocal_endpoint(self):
        with self.assertRaisesRegex(RuntimeError, "HTTP 307"):
            invoke("redirect")
        os.environ["RSIM_TOOL_URL"] = "http://example.invalid:80/tools/invoke"
        with self.assertRaisesRegex(RuntimeError, "RSIM_TOOL_URL"):
            invoke("anything")
        self.assertEqual(len(self.calls), 1)

    @unittest.skipUnless(os.name == "posix", "PATH shims require POSIX")
    def test_path(self):
        def run(*args, stdin=""):
            return subprocess.run(["ticket", *args], text=True, input=stdin, capture_output=True, timeout=5)

        before = os.environ["PATH"]
        with shims({"ticket new": "create_issue", "ticket list": "list_issues"}) as directory:
            title = "it's broken; $(false)"
            result = run("new", "--title", title, "--team-id=42")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), {"title": title, "team_id": "42"})
            self.assertEqual(json.loads(run("new", "--json-stdin", stdin='{"id":23}').stdout), {"id": 23})
            result = run("list")
            self.assertEqual((result.returncode, result.stdout), (1, ""))
            self.assertEqual(json.loads(result.stderr), {"error": "rate limited", "output": {"status": 429}})
            self.assertEqual(run("delete").returncode, 2)
            self.assertEqual(run("new", "--title").returncode, 2)
            self.assertEqual(run("new", "--json-stdin", stdin="[]").returncode, 2)
            self.assertEqual(len(self.calls), 3)
        self.assertEqual(os.environ["PATH"], before)
        self.assertFalse(directory.exists())

    def test_shell_only_dispatches_one_mapped_call(self):
        routes = {"ticket new": "create_issue"}
        with patch("subprocess.Popen", side_effect=AssertionError("unexpected subprocess")):
            self.assertEqual(shell('ticket new --title "bad link"', routes), {"title": "bad link"})
            for cmd in ("ticket close", "ticket new --json-stdin", "ticket new --title=x|cat",
                        "ticket new --title=$(pwd)", "ticket new > log", "ticket new; echo hi",
                        "ticket new --title=a&&true", "ticket new --title=`pwd`", "ticket new\nwhoami"):
                with self.subTest(cmd=cmd), self.assertRaises(ValueError):
                    shell(cmd, routes)
        self.assertEqual(len(self.calls), 1)

    def test_no_path_traversal(self):
        with self.assertRaises(ValueError), shims({"../ticket": "create_issue"}):
            self.fail("invalid command accepted")
