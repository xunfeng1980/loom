"""Host boundary tests without a model, Docker, sensor or network."""

import json
import unittest
from unittest.mock import patch

import run


class AgentBoundary(unittest.TestCase):
    request = {
        "resource": "sensor",
        "length": 8,
        "rule": "any_negative",
        "target": "monitor",
    }

    def test_parse_rejects_noncanonical_replies(self):
        good = json.dumps(self.request).encode()
        self.assertEqual(run.parse(good), self.request)
        for bad in [
            b"",
            b"null",
            good + good,
            good + b" " * run.LIMIT,
            b'{"length":16,' + good[1:],
            good.replace(b"8", b"8.0"),
            good.replace(b"8", b"true"),
            good.replace(b"monitor", b"http://example.invalid/"),
            good.replace(b"sensor", b"/data/file"),
            b'{"policy":"other",' + good[1:],
        ]:
            with self.subTest(value=bad), self.assertRaises(ValueError):
                run.parse(bad)

    def test_schema_leaves_authorization_to_loom(self):
        for change in ({"length": 16}, {"target": "other"}, {"rule": "both_negative"}):
            proposal = {**self.request, **change}
            self.assertEqual(run.parse(json.dumps(proposal).encode()), proposal)

    def test_agent_failure_never_invokes_broker(self):
        with (
            patch.object(run, "propose", side_effect=RuntimeError),
            patch.object(run, "submit") as submit,
        ):
            with self.assertRaises(RuntimeError):
                run.run("test", None)
            submit.assert_not_called()


if __name__ == "__main__":
    unittest.main()
