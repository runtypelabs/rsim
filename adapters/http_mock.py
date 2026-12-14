"""A closed urllib transport. No socket handler or fallback to the original API."""

import io
import json
from email.message import Message
from urllib.error import HTTPError
from urllib.parse import parse_qsl, urlsplit
from urllib.request import BaseHandler, OpenerDirector
from urllib.response import addinfourl

if __package__:
    from .rsim import ToolError, invoke
else:
    from rsim import ToolError, invoke


def mock_api(routes):
    """Map (method, exact URL without query) to tool name. Use opener.open as urlopen."""
    opener = OpenerDirector()
    opener.add_handler(_Routes(dict(routes)))
    return opener


class _Routes(BaseHandler):
    def __init__(self, routes):
        self.routes = routes

    def default_open(self, request):
        url = urlsplit(request.full_url)
        key = (request.get_method(), url._replace(query="", fragment="").geturl())
        if url.scheme not in ("http", "https") or key not in self.routes:
            return self.respond(request, 404, {"error": "unmapped route"})
        try:
            args = json.loads(request.data) if request.data is not None else {}
            if not isinstance(args, dict):
                raise ValueError
            for name, value in parse_qsl(url.query, keep_blank_values=True, strict_parsing=True):
                if name in args:
                    raise ValueError
                args[name] = value
        except (TypeError, ValueError):
            return self.respond(request, 400, {"error": "expected JSON object and distinct query keys"})
        try:
            output = invoke(self.routes[key], **args)
        except ToolError as error:
            status = error.output.get("status") if isinstance(error.output, dict) else None
            if not isinstance(status, int) or not 400 <= status <= 599:
                status = 500
            return self.respond(request, status, error.output)
        return self.respond(request, 200, output)

    @staticmethod
    def respond(request, status, output):
        data = io.BytesIO(json.dumps(output).encode())
        headers = Message()
        headers["Content-Type"] = "application/json"
        if status >= 400:
            raise HTTPError(request.full_url, status, "simulated API error", headers, data)
        return addinfourl(data, headers, request.full_url, status)
