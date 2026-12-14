import json
import unittest
from unittest.mock import patch
from urllib.error import HTTPError

from http_mock import mock_api
from rsim import ToolError

URL = "https://support.invalid/issues"


class ApiTest(unittest.TestCase):
    def setUp(self):
        self.api = mock_api({("POST", URL): "file_issue"})

    @patch("http_mock.invoke", return_value={"id": 42})
    def test_create_and_rate_limit(self, invoke):
        with self.api.open(URL + "?team=billing", b'{"title":"Missing receipt"}') as response:
            self.assertEqual(json.load(response), {"id": 42})
        invoke.assert_called_once_with("file_issue", team="billing", title="Missing receipt")
        invoke.side_effect = ToolError("retry", {"status": 429, "retry_after_ms": 500})
        with self.assertRaises(HTTPError) as caught:
            self.api.open(URL, b"{}")
        self.addCleanup(caught.exception.close)
        self.assertEqual(caught.exception.code, 429)
        self.assertEqual(json.load(caught.exception)["retry_after_ms"], 500)

    @patch("http_mock.invoke")
    def test_no_fallback_or_ambiguous_arguments(self, invoke):
        for url, data, code in [(URL, None, 404), (URL + "/unknown", b"{}", 404),
                                ("file:///missing", None, 404), (URL, b"[]", 400),
                                (URL + "?team=x", b'{"team":"y"}', 400)]:
            with self.assertRaises(HTTPError) as caught:
                self.api.open(url, data)
            self.addCleanup(caught.exception.close)
            self.assertEqual(caught.exception.code, code)
        invoke.assert_not_called()
