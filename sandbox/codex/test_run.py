"""Host boundary tests without a model, Docker, sensor or network."""

import json
from pathlib import Path
import subprocess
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

    def test_agent_container_stays_networkless_and_read_only(self):
        args = run.docker_args()
        self.assertIn("--network=none", args)
        self.assertIn("--read-only", args)
        self.assertNotIn("--privileged", args)

    def test_agent_failure_never_invokes_broker(self):
        with (
            patch.object(run, "propose", side_effect=RuntimeError),
            patch.object(run, "submit") as submit,
        ):
            with self.assertRaises(RuntimeError):
                run.run("test", None)
            submit.assert_not_called()

    def test_submit_generates_only_the_selected_l2s1_plan(self):
        for rule, variant in [("any_negative", "normal"), ("both_negative", "both-negative")]:
            calls = []

            def invoke(command, **_):
                calls.append(command)
                if command[0] == run.GENERATOR:
                    Path(command[2]).write_bytes(b"plan")
                    return subprocess.CompletedProcess(command, 0)
                return subprocess.CompletedProcess(
                    command, 0, stdout=b'{"executed":true}'
                )

            with self.subTest(rule=rule), patch.object(
                run.subprocess, "run", side_effect=invoke
            ):
                audit = run.submit({**self.request, "rule": rule}, "policy")
            self.assertTrue(audit["executed"])
            self.assertEqual(calls[0][:2], [run.GENERATOR, variant])
            self.assertEqual(calls[0][2].name, "detect.plan")
            self.assertEqual(calls[1][:4], [run.CLI, "execute", "--sandbox", "--plan"])
            self.assertNotIn("convert", calls[1])

    def test_generator_failure_never_invokes_broker(self):
        with patch.object(
            run.subprocess,
            "run",
            side_effect=subprocess.CalledProcessError(1, "detect"),
        ) as invoke:
            with self.assertRaises(subprocess.CalledProcessError):
                run.submit(self.request, "policy")
            self.assertEqual(invoke.call_count, 1)


if __name__ == "__main__":
    unittest.main()
