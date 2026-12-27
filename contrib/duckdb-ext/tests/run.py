"""Direct L2S1 file execution by the JIT-enabled DuckDB extension."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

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

    def pack(self, plan, path, name):
        dest = self.tmp / name
        subprocess.run([CLI, "pack", plan, "--input", path, "-o", dest],
                       check=True, capture_output=True)
        return dest

    def test_dataset_uses_no_sibling_plan(self):
        sample = ROOT / "assets/neware/first.loom.tar"
        second = self.pack(sample, sample.with_name("next.nda"), "new.loom.tar")
        rows = self.db.execute(
            "SELECT record_index, current_ampere FROM loom_run(?) WHERE voltage_volt > 3.5",
            [str(sample)],
        ).fetchall()
        self.assertEqual(rows, [(2, 0.0), (3, 0.5)])
        self.assertEqual(self.db.execute("SELECT * FROM loom_run(?)", [str(second)]).fetchall(), [
            (1, 10.0, 3.25, 0.75, 10, 0), (2, 131072.0, 3.5, -0.25, 131072, 1000000)
        ])
        with self.assertRaisesRegex(duckdb.Error, "supplies its input"):
            self.query(second, self.tmp / "missing")
        for option, message in [("max_input_bytes:=1", "input_budget"), ("max_steps:=0", "step_budget"),
                                ("stream:=true", "backend_unavailable")]:
            with self.assertRaisesRegex(duckdb.Error, message):
                self.db.execute(f"SELECT * FROM loom_run({quote(second)}, {option})").fetchall()

    def test_dataset_reopens_the_path_and_checks_the_complete_file(self):
        path = self.tmp / "current.loom.tar"
        original = (ROOT / "assets/neware/first.loom.tar").read_bytes()
        path.write_bytes(original)
        other = self.pack(path, ROOT / "assets/neware/next.nda", "other.loom.tar")
        self.db.execute(f"PREPARE latest AS FROM loom_run({quote(path)}) LIMIT 1")
        self.assertEqual(self.db.execute("EXECUTE latest").fetchone()[0], 1)
        for data, error in [(original[:-1], "invalid_dataset"), (original + b"!", "invalid_dataset"),
                            (other.read_bytes(), "changed after binding")]:
            path.write_bytes(data)
            with self.assertRaisesRegex(duckdb.Error, error):
                self.db.execute("EXECUTE latest").fetchall()
        path.write_bytes(original)
        self.db.execute("SET enable_external_access=false")
        with self.assertRaisesRegex(duckdb.Error, "Permission|disabled"):
            self.db.execute("EXECUTE latest").fetchall()

    def test_pinned_and_streaming_datasets(self):
        foo = ROOT / "assets/foozip"
        package = self.pack(foo / "foozip.substrait", foo / "sample.bin", "pinned.loom.tar")
        self.assertEqual(self.db.execute(f"FROM loom_run({quote(package)})").fetchall(),
                         [(100,), (103,), (105,), (109,)])
        sample = self.pack(PLANS / "packets.substrait", DATA / "kaitai/packets.bin", "packets.loom.tar")
        sql = f"FROM loom_run({quote(sample)}, stream:=true, chunk_bytes:=1)"
        self.assertEqual(self.db.execute(sql).fetchall(), [(3, 25.0, 31)])
        sample.write_bytes(sample.read_bytes()[:-1])
        with self.assertRaisesRegex(duckdb.Error, "invalid_dataset"):
            self.db.execute(sql).fetchall()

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

    def test_stream_global_aggregate_and_fresh_sessions(self):
        plan = PLANS / "variable.substrait"
        path = self.tmp / "stream.bin"
        good = (DATA / "kaitai/variable.bin").read_bytes()
        path.write_bytes(good)
        expected = self.query(plan, path).fetchall()
        for chunk in [1, 3, 65533]:
            options = f", stream := true, chunk_bytes := {chunk}, max_input_bytes := {len(good)}"
            self.assertEqual(self.query(plan, path, options).fetchall(), expected)
        self.db.execute(f"PREPARE agg AS SELECT * FROM loom_run({quote(plan)}, {quote(path)}, "
                        "stream := true, chunk_bytes := 3)")
        self.assertEqual(self.db.execute("EXECUTE agg").fetchall(), expected)
        path.write_bytes(good + good[:-1])
        with self.assertRaisesRegex(duckdb.Error, "truncated"):
            self.db.execute("EXECUTE agg").fetchall()
        path.write_bytes(good * 2)
        self.assertEqual(self.db.execute("EXECUTE agg").fetchall(), [(6, 67.0, 150)])

    def test_stream_limits_and_preflight(self):
        plan = PLANS / "variable.substrait"
        path = DATA / "kaitai/variable.bin"
        for key, value in [
            ("max_input_bytes", path.stat().st_size - 1), ("max_record_bytes", 5),
            ("max_steps", 79), ("max_output_cells", 2), ("max_output_bytes", 0),
        ]:
            with self.subTest(key=key), self.assertRaisesRegex(duckdb.Error, "budget|limit"):
                self.query(plan, path, f", stream := true, {key} := {value}").fetchall()
        missing = self.tmp / "missing"
        for options in [", chunk_bytes := 2", ", max_record_bytes := 3", ", stream := NULL",
                        ", stream := true, chunk_bytes := 0", ", stream := true, max_record_bytes := 0"]:
            with self.subTest(options=options), self.assertRaises(duckdb.BinderException):
                self.query(plan, missing, options)
        with self.assertRaisesRegex(duckdb.Error, "input path"):
            self.db.execute("SELECT * FROM loom_run(?, stream := true)", [str(plan)])
        rows = self.tmp / "rows.substrait"
        subprocess.run([CLI, "compile", DATA / "kaitai/variable.ksy", "-o", rows], check=True)
        with self.assertRaisesRegex(duckdb.Error, "stream/preflight"):
            self.query(rows, missing, ", stream := true")
        explain = self.db.execute(
            "EXPLAIN SELECT * FROM loom_run(?, ?, stream := true)", [str(plan), str(missing)]
        ).fetchall()
        self.assertIn("STREAM", str(explain))
        self.db.execute(f"PREPARE agg AS SELECT * FROM loom_run({quote(plan)}, {quote(path)}, stream := true)")
        self.db.execute(f"SET allowed_paths = [{quote(plan)}]")
        self.db.execute("SET enable_external_access=false")
        with self.assertRaisesRegex(duckdb.Error, "Permission|disabled"):
            self.db.execute("EXECUTE agg").fetchall()

    def test_stream_above_buffered_ceiling(self):
        plan = PLANS / "variable.substrait"
        path = self.tmp / "large.bin"
        batch = (DATA / "kaitai/variable.bin").read_bytes() * 10_000
        with path.open("wb") as output:
            for _ in range(192):
                output.write(batch)
        self.assertGreater(path.stat().st_size, 64 << 20)
        options = f", max_input_bytes := {path.stat().st_size}, max_steps := {80 * 1_920_000}"
        with self.assertRaisesRegex(duckdb.Error, "byte budget"):
            self.query(plan, path, options)
        result = self.query(plan, path, options + ", stream := true, chunk_bytes := 65533")
        self.assertEqual(result.fetchall(), [(5_760_000, 67.0, 150)])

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
