"""Compile and exercise standalone L2S1 sessions. Only Python stdlib is needed."""
import json
import subprocess
import tempfile
import unittest
from pathlib import Path

import server
import test_loopback

HERE = Path(__file__).resolve().parent
LOOM = HERE.parents[1] / "target/release/loom"
RUNTIME = LOOM.with_name("loom-runtime")


class TransitionTest(test_loopback.LiveCases, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.plan = Path(directory.name) / "tcp.substrait"
        subprocess.run([
            LOOM, "compile", HERE / "transition.sql", "--functions", HERE / "rules.sql",
            "--transition", "phase,cn,sn,src,dst,hdr,flags,seq_no,ack_no,n", "-o", cls.plan
        ], check=True)
        cls.counter = cls.plan.with_name("counter.substrait")
        subprocess.run([LOOM, "compile", HERE / "counter.sql", "--transition", "current_value,goal",
                        "-o", cls.counter], check=True)

    def test_no_echo_permission(self):
        events = [[50000, 8080, 80, 2, 100, 0, 0], [50000, 8080, 80, 16, 101, 501, 0],
                  [50000, 8080, 80, 24, 101, 501, 10]]
        p = subprocess.run([RUNTIME, "transition", self.plan, "--state", "[0,0,500]",
                            "--allow-actions", "[2,5]", "--max-events", "3"],
                           input="".join(json.dumps(e) + "\n" for e in events),
                           capture_output=True, text=True, timeout=10)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("action_denied", p.stderr)
        self.assertEqual([json.loads(line)["action"] for line in p.stdout.splitlines()], [2, 5])

    def test_host_checks_action_arguments(self):
        for args in ([501, 1, 17, 0, 3], [501, 1, 24, 0, 4], [501, 3, 24, 24, 3]):
            with self.assertRaises(ValueError):
                server.unpack_proposal({"state": [2, 104, 504], "action": 6, "args": args},
                                       bytes(20) + b"abc")

    def test_bounded_repeat_and_atomic_exhaustion(self):
        cmd = [RUNTIME, "transition", self.counter, "--state", "[0]", "--allow-actions",
               "[0,1]", "--until-action", "1", "--max-events", "3"]
        for goal, extra, error in [(3, [], None), (4, [], "event_budget"),
                                   (3, ["--max-steps", "1"], "step_budget"),
                                   (3, ["--max-input-bytes", "32"], "input_budget"),
                                   (3, ["--max-cells", "5"], "output_cell_budget"),
                                   (3, ["--max-bytes", "47"], "output_byte_budget"),
                                   (3, ["--max-scratch-bytes", "144"], "scratch_budget"),
                                   (3, ["--allow-functions", ""], "policy_denied")]:
            p = subprocess.run(cmd + extra, input=f"[{goal}]\n", text=True,
                               capture_output=True, timeout=10)
            if error:
                self.assertNotEqual(p.returncode, 0)
                self.assertIn(error, p.stderr)
                self.assertEqual(p.stdout, "")
            else:
                self.assertEqual(p.returncode, 0, p.stderr)
                rows = [json.loads(line) for line in p.stdout.splitlines()]
                self.assertEqual([(r["state"], r["action"]) for r in rows],
                                 [([1], 0), ([2], 0), ([3], 1)])


if __name__ == "__main__":
    unittest.main()
