"""Direct L2S1 file execution by the JIT-enabled DuckDB extension."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

if sys.platform == "darwin":
    sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
import duckdb


ROOT = Path(__file__).resolve().parents[3]
EXT = Path(os.environ.get("LOOM_JIT_EXTENSION", ROOT / "target/udf-jit/loom.duckdb_extension"))
CLI = Path(os.environ.get("LOOM_CLI", ROOT / "target/release/loom"))
PLANS = ROOT / "conformance/v1/plans"
DATA = ROOT / "assets/program-distribution"


def quote(path):
    return "'" + str(path).replace("'", "''") + "'"


class DirectRun(unittest.TestCase):
    def setUp(self):
        self.db = duckdb.connect(config={"allow_unsigned_extensions": "true"})
        self.addCleanup(self.db.close)
        self.db.execute("LOAD " + quote(EXT.resolve()))
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def query(self, plan, path, options=""):
        return self.db.execute("SELECT * FROM loom_run(?, ?" + options + ")", [str(plan), str(path)])

    def test_virtual_table_without_a_file(self):
        query = "SELECT * FROM loom_run(?)"
        rows = self.db.execute(query, [str(PLANS / "nullable.substrait")]).fetchall()
        self.assertEqual(rows, [(3, 2, 5, 2.5)])
        with self.assertRaisesRegex(duckdb.Error, "missing_input"):
            self.db.execute(query, [str(PLANS / "packets.substrait")]).fetchall()

    def test_rebinds_and_keeps_host_limits(self):
        plan = PLANS / "variable.substrait"
        path = self.tmp / "variable.bin"
        good = (DATA / "kaitai/variable.bin").read_bytes()
        path.write_bytes(good)
        self.db.execute(f"PREPARE sample AS SELECT * FROM loom_run({quote(plan)}, {quote(path)})")
        self.assertEqual(self.db.execute("EXECUTE sample").fetchall(), [(3, 67.0, 150)])
        path.write_bytes(good[:-1])
        with self.assertRaisesRegex(duckdb.Error, r"loom_run\[execute\]"):
            self.db.execute("EXECUTE sample").fetchall()
        path.write_bytes(good)
        for key, value in [
            ("max_steps", 79), ("max_input_bytes", len(good) - 1),
            ("max_output_cells", 2), ("max_output_bytes", 0),
        ]:
            with self.subTest(key=key), self.assertRaisesRegex(duckdb.Error, "budget|limit"):
                self.query(plan, path, f", {key} := {value}").fetchall()
        self.assertEqual(self.query(plan, path, ", max_steps := 80").fetchall(), [(3, 67.0, 150)])

    def test_sorted_rows_charge_scratch(self):
        sql = self.tmp / "sort.sql"
        sql.write_text("SELECT value FROM input_i32le ORDER BY value")
        plan = self.tmp / "sort.substrait"
        subprocess.run([CLI, "compile", sql, "-o", plan], check=True)
        path = DATA / "sensor.bin"
        self.assertEqual(self.query(plan, path).fetchall(), [(-5,), (18,), (20,), (24,), (31,)])
        with self.assertRaisesRegex(duckdb.Error, "scratch byte budget"):
            self.query(plan, path, ", max_scratch_bytes := 0").fetchall()

    def test_uses_immutable_plan_and_fresh_data(self):
        plan = self.tmp / "test.substrait"
        path = self.tmp / "sensor.bin"
        plan.write_bytes((PLANS / "sensor.substrait").read_bytes())
        path.write_bytes((DATA / "sensor.bin").read_bytes())
        self.db.execute(f"PREPARE readings AS SELECT * FROM loom_run({quote(plan)}, {quote(path)})")
        self.assertEqual(self.db.execute("EXECUTE readings").fetchall(), [(3, 20, 31, 75, 25.0)])
        path.write_bytes((DATA / "sensor2.bin").read_bytes())
        self.assertEqual(self.db.execute("EXECUTE readings").fetchall(), [(4, 21, 50, 132, 33.0)])
        plan.write_bytes(b"")
        with self.assertRaisesRegex(duckdb.Error, "plan"):
            self.db.execute("EXECUTE readings").fetchall()

    def test_nullable_text_and_multiple_vectors(self):
        for name, data in [("sensor", "packets"), ("variable", "variable")]:
            plan = self.tmp / (name + ".substrait")
            subprocess.run([CLI, "compile", DATA / "kaitai" / (name + ".ksy"), "-o", plan], check=True)
            path = DATA / "kaitai" / (data + ".bin")
            if name == "sensor":
                rows = self.query(plan, path).fetchall()
                self.assertEqual(rows[0], (5, False, 1, -5, None, 3, "北", -50))
                self.assertEqual(rows[-1], (5, True, 3, 31, 93, 7, "outdoor", 310))
            else:
                repeated = self.tmp / "many.bin"
                repeated.write_bytes(path.read_bytes() * 1001)
                rows = self.query(plan, repeated).fetchall()
                self.assertEqual(rows, [(-100, 2, "ff00", 0), (19, 4, "736b6970", 12),
                                        (20, 0, "", 50), (31, 1, "80", 60), (150, 3, "616263", 100)] * 1001)

    def test_preflight_and_file_permissions(self):
        missing = self.tmp / "missing"
        plan = PLANS / "packets.substrait"
        explain = self.db.execute(
            "EXPLAIN SELECT * FROM loom_run(?, ?)", [str(plan), str(missing)]
        ).fetchall()
        self.assertIn("L2S1_JIT", str(explain))
        with self.assertRaisesRegex(duckdb.Error, r"loom_run\[plan\]"):
            self.query(PLANS / "truncated.substrait", missing)
        with self.assertRaisesRegex(duckdb.Error, r"loom_run\[preflight\]"):
            self.query(PLANS / "nullable.substrait", missing)
        with self.assertRaisesRegex(duckdb.Error, "local regular file"):
            self.query(plan, "https://example.invalid/a.bin")
        path = DATA / "kaitai/packets.bin"
        self.db.execute(f"PREPARE test AS SELECT * FROM loom_run({quote(plan)}, {quote(path)})")
        self.db.execute(f"SET allowed_paths = [{quote(plan)}]")
        self.db.execute("SET enable_external_access=false")
        with self.assertRaisesRegex(duckdb.Error, "Permission|disabled"):
            self.db.execute("EXECUTE test").fetchall()


if __name__ == "__main__":
    unittest.main()
