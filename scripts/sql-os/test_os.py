"""Differential tests for the standalone SQL OS transition, using only stdlib."""
from collections import deque
from copy import deepcopy
import json
import random
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
LOOM = HERE.parents[1] / "target/release/loom"
RUNTIME = LOOM.with_name("loom-runtime")
INPUTS = "os_mode,running_pid,p1,p2,p3,owner1,word1,owner2,word2,op,pid,slot_id,arg"
DENY, BOOT, CREATE, YIELD, BLOCK, WAKE, ALLOC, FREE, WRITE, READ, EXIT, HALT, TICK = range(13)
LOW, HIGH = -(1 << 63), (1 << 63) - 1
PIDS = (1, 2, 3)
SLOTS = (1, 2)


class Model:
    """Enumerate enabled operations from process sets and a sparse memory map."""

    def __init__(self):
        self.mode = self.current = 0
        self.ready = set()
        self.blocked = set()
        self.memory = {}

    def enabled(self):
        if self.mode == 0:
            yield BOOT, 0, 0
        if self.mode != 1:
            return
        if not self.ready and not self.blocked:
            yield HALT, 0, 0
        for pid in PIDS:
            if pid not in self.ready:
                yield (WAKE if pid in self.blocked else CREATE), pid, 0
        if self.current:
            yield TICK, 0, 0
            for op in (YIELD, BLOCK, EXIT):
                yield op, self.current, 0
            for slot in SLOTS:
                if slot not in self.memory:
                    yield ALLOC, self.current, slot
                elif self.memory[slot][0] == self.current:
                    for op in (FREE, WRITE, READ):
                        yield op, self.current, slot

    def step(self, event):
        op, pid, slot, arg = event
        result = 0
        if (arg and op != WRITE) or (op, pid, slot) not in self.enabled():
            op = DENY
        elif op == BOOT:
            self.mode = 1
        elif op == HALT:
            self.mode = 2
        elif op in (CREATE, WAKE):
            self.blocked.discard(pid)
            self.ready.add(pid)
            self.current = self.current or pid
        elif op in (TICK, YIELD, BLOCK, EXIT):
            if op in (BLOCK, EXIT):
                self.ready.remove(pid)
            if op == BLOCK:
                self.blocked.add(pid)
            if op == EXIT:
                self.memory = {k: v for k, v in self.memory.items() if v[0] != pid}
            order = PIDS[self.current:] + PIDS[:self.current]
            self.current = next((p for p in order if p in self.ready), 0)
        elif op in (ALLOC, WRITE):
            self.memory[slot] = (pid, arg)
        elif op == FREE:
            del self.memory[slot]
        elif op == READ:
            result = self.memory[slot][1]

        state = [self.mode, self.current]
        state.extend(2 if p in self.blocked else int(p in self.ready) for p in PIDS)
        for k in SLOTS:
            state.extend(self.memory.get(k, (0, 0)))
        return {"state": state, "action": op, "args": [result]}


class OsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.plan = Path(directory.name) / "os.substrait"
        subprocess.run([LOOM, "compile", HERE / "kernel.sql", "--transition", INPUTS,
                        "-o", cls.plan], check=True)

    def check_trace(self, events, *, actions=range(13), limit=100, extra=(),
                    error=None, committed=None):
        proc = subprocess.run([
            RUNTIME, "transition", self.plan, "--state", json.dumps([0] * 9),
            "--allow-actions", json.dumps(list(actions)), "--max-events", str(limit), *extra
        ], input="".join(json.dumps(e) + "\n" for e in events),
            text=True, capture_output=True, timeout=10)
        if error:
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn(error, proc.stderr)
        else:
            self.assertEqual(proc.returncode, 0, proc.stderr)
        rows = proc.stdout.splitlines()
        self.assertEqual(len(rows), len(events[:committed]))
        model = Model()
        for i, (event, row) in enumerate(zip(events, rows)):
            self.assertEqual(json.loads(row), model.step(event), f"event {i}: {event}")

    def test_shipped_replay(self):
        self.assertEqual(self.plan.read_bytes(), (HERE / "os.substrait").read_bytes())
        events = [json.loads(line) for line in (HERE / "events.jsonl").read_text().splitlines()]
        self.assertEqual((HERE / "events.bin").read_bytes(),
                         b"".join(struct.pack("<4q", *event) for event in events))
        self.check_trace(events)
        self.check_trace(events, actions=[a for a in range(13) if a != WRITE],
                         error="action_denied", committed=5)
        log = subprocess.check_output([sys.executable, "-S", HERE / "demo.py"],
                                      text=True, timeout=10).splitlines()
        self.assertEqual(len(log), len(events))
        self.assertEqual(log[7], "08 DENY READ pid=2 slot=1 | SCHED next_pid=2")
        self.assertIn("result=42", log[10])
        self.assertIn("result=0", log[15])
        self.assertIn("result=0", log[21])
        self.assertEqual(log[-1], "25 HALT | SCHED next_pid=0")

    def test_binary_framing(self):
        path = self.plan.with_name("bad.bin")
        for size, error in [(31, "truncated"), (101 * 32, "max-events")]:
            path.write_bytes(bytes(size))
            proc = subprocess.run([sys.executable, "-S", HERE / "demo.py", path],
                                  text=True, capture_output=True, timeout=10)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn(error, proc.stderr)
            self.assertEqual(proc.stdout, "")

    def test_scheduler(self):
        self.check_trace([
            (CREATE, 1, 0, 0), (BOOT, 1, 0, 0), (BOOT, 0, 1, 0), (BOOT, 0, 0, LOW),
            (BOOT, 0, 0, 0), (BOOT, 0, 0, 0), (TICK, 0, 0, 0), (ALLOC, 0, 1, 0),
            (CREATE, 3, 0, 0), (YIELD, 3, 0, 0), (TICK, 0, 0, 0), (BLOCK, 3, 0, 0),
            (HALT, 0, 0, 0), (EXIT, 0, 0, 0), (WAKE, 3, 0, 0), (CREATE, 2, 0, 0),
            (CREATE, 1, 0, 0), (YIELD, 2, 0, 0), (TICK, 0, 0, 0), (BLOCK, 1, 0, 0),
            (WAKE, 1, 0, 0), (EXIT, 2, 0, 0), (EXIT, 3, 0, 0), (EXIT, 1, 0, 0),
            (HALT, 1, 0, 0), (HALT, 0, 2, 0), (HALT, 0, 0, HIGH),
            (HALT, 0, 0, 0), (BOOT, 0, 0, 0), (CREATE, 3, 0, 0), (HALT, 0, 0, 0),
        ])

    def test_memory_isolation_and_reclamation(self):
        self.check_trace([
            (BOOT, 0, 0, 0), (CREATE, 1, 0, 0), (CREATE, 2, 0, 0), (ALLOC, 1, 1, 0),
            (WRITE, 1, 1, LOW), (READ, 1, 1, 0), (ALLOC, 1, 1, 0), (BLOCK, 1, 0, 0),
            (READ, 1, 1, 0), (READ, 2, 1, 0), (WRITE, 2, 1, 99), (FREE, 2, 1, 0),
            (ALLOC, 2, 1, 0), (ALLOC, 2, 2, 0), (WRITE, 2, 2, HIGH), (READ, 2, 2, 0),
            (WAKE, 1, 0, 0), (EXIT, 2, 0, 0), (READ, 1, 1, 0), (ALLOC, 1, 2, 0),
            (READ, 1, 2, 0), (FREE, 1, 1, 0), (ALLOC, 1, 1, 0), (READ, 1, 1, 0),
            (WRITE, 1, 1, -7), (WRITE, 1, 2, 8), (EXIT, 1, 0, 0), (CREATE, 1, 0, 0),
            (READ, 1, 2, 0), (ALLOC, 1, 1, 0), (READ, 1, 1, 0),
        ])

    def test_random_traces(self):
        for seed in range(10):
            rng = random.Random(seed)
            model = Model()
            events = []
            for _ in range(100):
                # Keep the session live and often exercise an enabled operation.
                op, pid, slot = rng.choice([e for e in model.enabled() if e[0] != HALT])
                arg = rng.randint(LOW, HIGH) if op == WRITE else 0
                event = [op, pid, slot, arg]
                if rng.random() < 0.45:
                    event[rng.randrange(4)] = rng.choice([LOW, HIGH, -1, 4, rng.randint(LOW, HIGH)])
                elif rng.random() < 0.3:
                    event = [rng.randrange(HALT), rng.randrange(4), rng.randrange(3), 0]
                events.append(event)
                model.step(event)
            with self.subTest(seed=seed):
                self.check_trace(events)

    def test_reachable_active_states(self):
        """Explore all active states for two word values, including a stored zero."""
        def key(model):
            return (model.current, frozenset(model.ready), frozenset(model.blocked),
                    frozenset(model.memory.items()))

        boot = (BOOT, 0, 0, 0)
        start = Model()
        start.step(boot)
        queue = deque([(start, [])])
        seen = {key(start)}
        events = [boot]
        while queue:
            model, path = queue.popleft()
            for op, pid, slot in model.enabled():
                if op == HALT:  # End-of-session behavior is tested separately.
                    continue
                for arg in ((0, -1) if op == WRITE else (0,)):
                    event = (op, pid, slot, arg)
                    target = deepcopy(model)
                    target.step(event)
                    if key(target) not in seen:
                        seen.add(key(target))
                        queue.append((deepcopy(target), path + [event]))

                    # Reach each edge from a booted, empty process table.
                    events.extend(path)
                    events.append(event)
                    for k, (owner, _) in target.memory.items():
                        if target.current and owner != target.current:
                            events.extend((bad, target.current, k, 0)
                                          for bad in (READ, WRITE, FREE, ALLOC))
                    # Drain processes before replaying the next path in this session.
                    while target.current or target.blocked:
                        cleanup = ((EXIT, target.current, 0, 0) if target.current
                                   else (WAKE, min(target.blocked), 0, 0))
                        self.assertNotEqual(target.step(cleanup)["action"], DENY)
                        events.append(cleanup)
                    if len(events) >= 4000:
                        self.check_trace(events, limit=len(events))
                        events = [boot]
        self.check_trace(events, limit=len(events))
        self.assertEqual(len(seen), 1067)

    def test_host_limits(self):
        events = [(BOOT, 0, 0, 0), (CREATE, 1, 0, 0), (EXIT, 1, 0, 0)]
        self.check_trace(events, actions=[0, BOOT, EXIT], error="action_denied", committed=1)
        self.check_trace(events * 2, actions=range(1, 13), error="action_denied", committed=3)
        self.check_trace(events, limit=2, error="event_budget", committed=2)
        self.check_trace(events, extra=["--max-input-bytes", "104"],
                         error="input_budget", committed=1)
        self.check_trace(events, extra=["--max-steps", "1"], error="step_budget", committed=0)

    def test_malformed_frames(self):
        for bad in ([1, 0, 0], [1, 0, 0, 0, 0], [1, False, 0, 0], [8, 1, 1, HIGH + 1]):
            with self.subTest(event=bad):
                error = "transition_event_width" if len(bad) != 4 else "array of integers"
                self.check_trace([(BOOT, 0, 0, 0), bad, (CREATE, 1, 0, 0)],
                                 error=error, committed=1)


if __name__ == "__main__":
    unittest.main()
